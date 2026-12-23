"""Verifier building blocks, end to end, as the ``policy-desk`` Service.

``policy-review`` runs every action kind (``extract``, ``agent``, ``code``)
and every Run check kind (``assert``, ``trace``, ``agent``, ``code``) over an
answer, its refund policy PDF, and the trace that produced it;
``document-formats`` extracts each of the nine extractable formats into its
locked output. Drift checks run on schedules in
``test_scheduled_drift_alerts_operator``, ``test_observe_a_run``, and
``test_verify_in_real_time``.

The session's local model provider stands in for the gateway's upstream: the
refund reader first calls ``fs.extract`` on its workspace copy of the policy and
then answers a 100-dollar limit, the policy judge passes every answer with a
citation unless the answer names a scripted case, and the ``tool-review``
investigator calls the Card, Bifrost, and code tools at once and then
finishes, or on ``NESTED`` makes its Card and Bifrost calls from one
``code.run`` program; ``evidence-reduction`` reads twenty notes from one
program per Agent. Scripted answer texts also fail the reader's provider, schema, and
deadline and the code step and check; scoped and delegated principals
exercise every tool grant.

Uploaded Artifacts are published as exact files and mounted by selection:
``handbook-desk``'s two judges read the original handbook with ``fs.read``
and cite the line holding a fresh
marker, and the file probe's scripted Agent plays real ``fs.*`` calls over
selected mounts so each journey asserts exactly what the tools returned.
"""

from __future__ import annotations

import base64
import contextlib
import hashlib
import io
import json
import runpy
import secrets
import shutil
import struct
import time
import zlib
from collections.abc import Callable, Iterator, Mapping, Sequence
from pathlib import Path
from typing import TYPE_CHECKING, Any, TypeVar, cast

import httpx
import pytest
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from pydantic import BaseModel, RootModel
from wyrd import WyrdError, verify
from wyrd.auth import Principals
from wyrd.bifrost import Bifrost
from wyrd.cards import CardKind, CardRef, Cards, VersionBump
from wyrd.client import WyrdClient
from wyrd.experiment import search_runs, start_run
from wyrd.otel import span_exporter
from wyrd.prompt import Prompt
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer, cli

from ..upstream import Receiver
from .conftest import (
    LINE_ONE,
    LINE_TWO,
    MLFLOW_PAGES,
    MLFLOW_PLOT,
    MLFLOW_REPORT,
    MLFLOW_RUN,
    MLFLOW_RUNS,
    MLFLOW_RUNS_SCHEMA,
    MLFLOW_SCORES,
    MLFLOW_THUMB,
    OVER,
)
from .support import (
    FIXTURES,
    client_of,
    declare,
    details,
    pull,
    rooted,
    service_key,
    timeline,
)
from .test_local_development import configure_gateway

if TYPE_CHECKING:
    from wyrd.experiment import RunQuery
    from wyrd.verify import RequirementResult, StepResult, ToolCallRecord, ToolId

pytestmark = pytest.mark.integration

DataT = TypeVar("DataT")
"""The custom data type a typed result carries."""

WAIT_SECONDS = 90.0
"""How long a test waits for a queued execution."""

POLICY = FIXTURES.parent / "examples/support-desk/service/refund-policy.pdf"
"""The policy every review reads: the support desk's checked-in refund policy."""

CONFORMING = "Refunds follow our policy."
"""An answer naming no scripted case, which names the policy."""

ANSWER_TEXT = [{"slot": "answer", "locator": {"json_pointer": "/text"}}]
"""The citation of the answer's text, which every cited Verdict of the story names."""

TOOLS = ("cards.get", "bifrost.query", "code.run")
"""The three built-ins the investigator calls, in call order."""

CONTROLS = ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"]
"""The only tools a hosted Agent with a selection offers its model, in order."""

DENIED = "WYRD_PERMISSION_403_DENIED_RBAC"

QUERY_FORBIDDEN = "WYRD_VALA_403_QUERY_FORBIDDEN"
"""A query the caller may make on a table no grant covers.

Card read admits the query surface for managed verification rows; an
ordinary telemetry table still needs its own query grant.
"""
"""The stable code of a permission denial, carried by every denied tool call's error."""

VERIFIES = ["verifier:run", "gateway:invoke"]
"""The permissions every ``tool-review`` principal holds."""

DOCUMENTS = {
    "sample.pdf": {"format": "pdf", "pages": [{"number": 1, "text": "Refunds"}]},
    "sample.pptx": {
        "format": "pptx",
        "slides": [
            {
                "number": 1,
                "title": None,
                "paragraphs": ["a"],
                "tables": [{"rows": [["x", ""]]}],
                "notes": "",
            }
        ],
    },
    "sample.docx": {
        "format": "docx",
        "blocks": [
            {"kind": "paragraph", "text": "Refund policy", "style": "Heading1"},
            {"kind": "table", "rows": [["Window", "Days"], ["Standard", "30"]]},
        ],
    },
    "sample.xlsx": {
        "format": "xlsx",
        "sheets": [
            {
                "name": "Refunds",
                "cells": [
                    {"address": "A1", "value": "Days", "formula": None, "error": None},
                    {"address": "B2", "value": 30, "formula": None, "error": None},
                    {"address": "C3", "value": None, "formula": "=1/0", "error": "#DIV/0!"},
                    {"address": "D4", "value": True, "formula": None, "error": None},
                ],
            }
        ],
    },
    "sample.csv": {"format": "csv", "rows": [["a", "b"], ["1", "2"]]},
    "sample.json": {"format": "json", "value": {"nested": [1, None]}},
    "sample.txt": {"format": "text", "text": ""},
    "sample.md": {"format": "markdown", "text": "# Title"},
    "sample.html": {"format": "html", "text": "<p>x</p>"},
}
"""Each extractable sample beside its exact locked extract output."""


@pytest.fixture(scope="module")
def policy_desk_bundle(
    wyrd_server: WyrdTestServer, cards: Cards, tmp_path_factory: pytest.TempPathFactory
) -> Path:
    """The ``policy-desk`` Service, registered and downloaded, with ``openai`` deployed."""
    configure_gateway(WyrdClient())
    declare(cards, "cards/verifier_building_blocks/policy-desk.yaml")
    return pull(cards, "policy-desk", tmp_path_factory.mktemp("policy-desk"))


@pytest.fixture(scope="module")
def policy_desk_key(policy_desk_bundle: Path) -> str:
    """The ``policy-desk`` Service's own key."""
    return service_key("policy-desk")


@pytest.fixture
def desk(
    request: pytest.FixtureRequest, policy_desk_bundle: Path, policy_desk_key: str
) -> Iterator[WyrdState]:
    """The hydrated ``policy-desk`` Service acting as its own key, Bifrost started.

    Telemetry is installed only for a test that asks for fresh providers.
    """
    state = WyrdState.from_path(policy_desk_bundle, WyrdClient(credential=policy_desk_key))
    state.configure(telemetry="fresh_telemetry_providers" in request.fixturenames)
    state.start_bifrost()
    yield state
    state.shutdown()


@pytest.fixture
def isolated_desk(receiver: Receiver, tmp_path: Path) -> Iterator[WyrdState]:
    """A ``desk`` on its own server.

    A failed provider call takes the tenant's deployment out of selection for
    the gateway cooldown, so a test that fails the provider must not share the
    session tenant with the tests after it.
    """
    with WyrdTestServer(verification_runtime=True, provider_base_url=receiver.url):
        cards = Cards()
        configure_gateway(WyrdClient())
        declare(cards, "cards/verifier_building_blocks/policy-desk.yaml")
        bundle = pull(cards, "policy-desk", tmp_path)
        state = WyrdState.from_path(bundle, WyrdClient(credential=service_key("policy-desk")))
        state.start_bifrost()
        yield state
        state.shutdown()


def review(
    desk: WyrdState, text: str, refund: int, trace_id: str | None = None
) -> verify.VerificationResult:
    """Verify an answer offering ``refund`` dollars with ``policy-review`` now."""
    inputs: dict[str, Any] = {
        "answer": {"text": text, "refund": refund},
        "policy": verify.File(POLICY),
    }
    if trace_id is not None:
        inputs["trace"] = trace_id
    return desk.run().observe.verify("policy-review", **inputs)


def requirement(result: verify.VerificationResult[DataT], id: str) -> RequirementResult[DataT]:
    """The requirement ``id`` of ``result``."""
    [found] = [each for each in result.requirements if each["id"] == id]
    return found


def step(
    result: verify.VerificationResult, id: str, client: WyrdClient | None = None
) -> StepResult:
    """The step ``id`` that ``result``'s execution ran, read from its details as ``client``."""
    steps = details(result.execution_id, client)["outcome"]["steps"]
    [found] = [each for each in steps if each["id"] == id]
    return found


def record_trace(
    desk: WyrdState, server: WyrdTestServer, outer: str, inner: str, policy_id: str
) -> str:
    """Export span ``outer``, carrying ``policy_id``, with child ``inner``, and return the trace ID.

    Stored spans order by start time, so ``outer`` is the trace document's
    ``spans[0]`` and ``inner`` its ``spans[1]``.
    """
    tracer = trace.get_tracer("journey.policy")
    with tracer.start_as_current_span(outer, attributes={"policy_id": policy_id}) as span:
        with tracer.start_as_current_span(inner):
            pass
    desk.flush()
    trace_id = format(span.get_span_context().trace_id, "032x")
    assert len(timeline(server, trace_id)) == 2, "both spans are stored"
    return trace_id


def record_whole_trace(desk: WyrdState, server: WyrdTestServer, trace_id: str | None = None) -> str:
    """Export the desk's ``retrieve`` span with an untagged writer's ``score`` span inside it, and return the trace ID.

    Given ``trace_id``, both spans join that trace.
    """
    writer = TracerProvider()
    writer.add_span_processor(SimpleSpanProcessor(span_exporter(client_of(server))))
    parent = None
    if trace_id is not None:
        remote = trace.SpanContext(
            int(trace_id, 16),
            int(secrets.token_hex(8), 16),
            is_remote=True,
            trace_flags=trace.TraceFlags(trace.TraceFlags.SAMPLED),
        )
        parent = trace.set_span_in_context(trace.NonRecordingSpan(remote))
    with trace.get_tracer("journey.desk").start_as_current_span("retrieve", context=parent) as span:
        with writer.get_tracer("journey.scorer").start_as_current_span("score"):
            pass
    writer.shutdown()
    desk.flush()
    traced = format(span.get_span_context().trace_id, "032x")
    assert len(timeline(server, traced)) == 2, "both spans are stored"
    return traced


SCORED_TEXT = "Refunds follow our policy."
"""The ``scored-review`` answer naming no scripted case: four words."""

SCORED_DATA = {
    "helpful": {"score": 0.9, "category": "refund"},
    "well-formed": {"score": 0.5, "category": "format"},
    "tally-counted": {"words": 4},
}
"""The custom data each scored ``scored-review`` requirement returns for ``SCORED_TEXT``."""


class Score(BaseModel):
    """A score with its category."""

    score: float
    category: str


class Tally(BaseModel):
    """A word count."""

    words: int


class Scored(RootModel[Score | Tally]):
    """Either scored shape ``scored-review`` returns."""


class Numbers(RootModel[dict[str, float]]):
    """Numbers only, which the scores' text categories do not fit."""


class RetainedOutput(BaseModel):
    """One retained result's output record as JSON text."""

    output: str


def scored_review(desk: WyrdState, text: str = SCORED_TEXT) -> verify.VerificationResult:
    """Verify ``text`` with ``scored-review`` now."""
    return desk.run().observe.verify("scored-review", answer={"text": text})


def submit_scored(desk: WyrdState, text: str = SCORED_TEXT) -> verify.Execution:
    """Submit ``text`` to ``scored-review`` and return its queued execution."""
    execution = desk.run().observe.submit("scored-review", answer={"text": text})
    assert isinstance(execution, verify.Execution)
    return execution


def assert_scored(requirements: list[RequirementResult]) -> None:
    """Assert the plain judges pass without data and the scored checks keep their exact data."""
    by_id = {each["id"]: each for each in requirements}
    for id in ("polite", "on-topic"):
        assert by_id[id]["outcome"] == "passed", by_id[id]
        assert "data" not in by_id[id], id
    assert by_id["helpful"]["outcome"] == "passed"
    assert by_id["well-formed"]["outcome"] == "failed"
    assert by_id["tally-counted"]["outcome"] == "passed"
    assert by_id["tally-counted"]["step"] == "tally"
    for id, data in SCORED_DATA.items():
        assert by_id[id]["data"] == data, id
        assert by_id[id]["citations"] == ANSWER_TEXT, id


def scored_calls(receiver: Receiver) -> int:
    """How many scored-judge calls the local provider has answered."""
    return sum("SCORE:" in json.dumps(each.body) for each in receiver.to("/v1/chat/completions"))


class Hits(BaseModel):
    """The ``evidence-reduction`` check's custom data: the notes over the limit."""

    hits: list[str]


class Attribution(BaseModel):
    """One retained result's subject and actor."""

    sub_principal_id: str
    act_principal_id: str


def grants(tool_scope: str | dict[str, object]) -> list[str | dict[str, object]]:
    """Run and read Verifiers, read Executions, invoke the gateway, read Cards and Bifrost, and call the tools ``tool_scope`` covers."""
    return [
        {"resource": "verifier", "action": "run", "scope": "all"},
        {"resource": "verifier", "action": "read", "scope": "all"},
        {"resource": "executions", "action": "read", "scope": "all"},
        {"resource": "gateway", "action": "invoke", "scope": "all"},
        {"resource": "tool", "action": "invoke", "scope": tool_scope},
        {"resource": "cards", "action": "read", "scope": "all"},
        {"resource": "bifrost_query", "action": "read", "scope": "all"},
    ]


def principal_id(name: str) -> str:
    """The id of the principal named ``name``."""
    return Principals.connect().list(name=name)["principals"][0]["principal_id"]


def investigate(bundle: Path, client: WyrdClient, question: str) -> verify.VerificationResult:
    """Ask the investigator ``question`` with ``tool-review`` now, as ``client``."""
    return WyrdState.from_path(bundle, client).run().observe.verify("tool-review", question)


def assert_tools(
    result: verify.VerificationResult,
    receiver: Receiver,
    question: str,
    allowed: Sequence[str],
    query_denial: str = DENIED,
) -> None:
    """Assert each of ``TOOLS`` was called once, in order, and only ``allowed`` returned output.

    Every other call was denied and returned nothing, a denied ``bifrost.query``
    with ``query_denial`` and any other call with ``DENIED``; the
    model's tool turn shows the policy desk's Card only when its read was
    allowed.
    """
    investigate = step(result, "investigate")
    assert investigate["status"] == "succeeded", question
    calls = investigate.get("tool_calls", [])
    assert [call["tool"] for call in calls] == list(TOOLS), question
    for call, tool in zip(calls, TOOLS, strict=True):
        if tool in allowed:
            assert "error" not in call, (question, call)
            assert "output_sha256" in call, (question, tool)
            assert call["returned_bytes"] > 0, (question, tool)
        else:
            expected = query_denial if tool == TOOLS[1] else DENIED
            assert expected in call.get("error", ""), (question, call)
            assert (call.get("output_sha256"), call["returned_bytes"]) == (None, 0), (
                question,
                tool,
            )
    turn = next(
        body
        for body in (json.dumps(each.body) for each in receiver.to("/v1/chat/completions"))
        if question in body and '"role": "tool"' in body
    )
    assert ("document-formats" in turn) == (TOOLS[0] in allowed), (
        f"{question}: the Card reaches the model only when its read is allowed"
    )


def test_policy_review_runs_every_action_and_check_kind(
    fresh_telemetry_providers: None,
    desk: WyrdState,
    wyrd_server: WyrdTestServer,
    receiver: Receiver,
) -> None:
    trace_id = record_trace(desk, wyrd_server, "lookup-policy", "draft-answer", "refunds")
    asked = len(receiver.to("/v1/chat/completions"))

    result = review(desk, CONFORMING, 50, trace_id)

    assert result.verdict == "passed", result.requirements
    assert result.subject == desk.root_ref
    text = step(result, "policy-text")
    output = cast("dict[str, Any]", text.get("output"))
    assert (text["status"], output["format"]) == ("succeeded", "pdf")
    assert text["provenance"]["kind"] == "extract"
    rules = step(result, "refund-rules")
    assert (rules["status"], rules["output"]) == ("succeeded", {"max_refund": 100})
    assert [call["tool"] for call in rules["tool_calls"]] == ["fs.extract"]
    facts = step(result, "answer-facts")
    assert (facts["status"], facts["output"]) == ("succeeded", {"within_limit": True})
    assert facts["provenance"]["kind"] == "code"
    for id in (
        "policy-has-text",
        "limit-found",
        "refund-within-limit",
        "policy-looked-up",
        "answer-drafted-after-lookup",
        "lookup-read-refunds",
        "follows-policy",
        "names-the-policy",
    ):
        assert requirement(result, id)["outcome"] == "passed", id
    assert requirement(result, "follows-policy")["citations"] == ANSWER_TEXT
    assert requirement(result, "names-the-policy")["citations"] == ANSWER_TEXT
    [judge] = [
        each.body
        for each in receiver.to("/v1/chat/completions")[asked:]
        if "Claim:" in str(each.body)
    ]
    assert "tools" not in judge, "the judge is offered no tools"


def test_refund_over_the_limit_fails_the_assertion(desk: WyrdState) -> None:
    result = review(desk, CONFORMING, 500)

    assert result.verdict == "failed"
    over = requirement(result, "refund-within-limit")
    assert (over["outcome"], over["actual"]) == ("failed", False)


def test_judge_verdict_fails_the_agent_check(desk: WyrdState) -> None:
    result = review(desk, "REFUSE-POLICY: no refunds, policy or not.", 50)

    judged = requirement(result, "follows-policy")
    assert judged["outcome"] == "failed"
    assert len(judged["citations"]) == 1, judged
    assert result.verdict == "failed"


def test_uncited_judge_verdict_passes_as_authored(desk: WyrdState) -> None:
    result = review(desk, "UNCITED: refunds follow our policy.", 50)

    judged = requirement(result, "follows-policy")
    assert (judged["outcome"], judged["reason"], judged.get("citations") or []) == (
        "passed",
        "trust me",
        [],
    ), judged


def cited(answer: str, **check: Any) -> RequirementResult:
    """Verify the one-word ``answer`` with a citing judge's ``Check.agent(..., **check)``."""
    judge = verify.Agent(
        "citing-judge",
        prompt=Prompt.openai_chat(
            "gpt-test", messages="CITING JUDGE. Report: ${answer}", response_format="verdict"
        ),
        execution_route=verify.ExecutionRoute.wyrd_gateway(deployment="openai"),
    )
    verifier = verify.Verifier(
        "citing",
        inputs={"answer": str},
        requirements=[
            verify.Requirement(
                "ready",
                "The report is ready.",
                verify.Check.agent(judge, inputs={"answer": "inputs.answer"}, **check),
            )
        ],
    )
    name = "citing-required" if check else "citing-optional"
    state = WyrdState.declare(verify.Service(name).verified_by([verifier]), WyrdClient())
    [judged] = state.run().observe.verify("citing", answer=answer).requirements
    return judged


@pytest.mark.usefixtures("policy_desk_bundle")
def test_agent_calls_a_registered_mcp_server_by_its_exact_identity(
    wyrd_server: WyrdTestServer,
    receiver: Receiver,
    cards: Cards,
    tmp_path: Path,
) -> None:
    """An authored Agent selects a registered MCP server and its call reads back typed.

    The administrator registers the session's ``/mcp`` server as the
    ``mlflow`` Mcp Card and declares a judge that selects its
    ``search_runs``. A caller granted that exact Card UID and tool reaches
    the server: the model receives its runs and the record names the UID,
    the upstream tool and the Card version. A caller granted another tool of
    the same Card is refused before anything reaches the server.
    """
    registered = cards.declare(
        verify.Mcp("mlflow", "1.0.0", transport="http", url=f"{receiver.url}/mcp")
    ).root
    uid = str(registered.uid)
    judge = verify.Agent(
        "mlflow-judge",
        prompt=Prompt.openai_chat(
            "gpt-test", messages="MLFLOW JUDGE. Answer: ${answer}", response_format="verdict"
        ),
        execution_route=verify.ExecutionRoute.wyrd_gateway(deployment="openai"),
        tool_sources=[verify.ToolSource.mcp("mlflow", version="1.0.0", only=["search_runs"])],
    )
    verifier = verify.Verifier(
        "mlflow-judged",
        inputs={"answer": str},
        requirements=[
            verify.Requirement(
                "agrees",
                "The answer agrees with the tracked runs.",
                verify.Check.agent(judge, inputs={"answer": "inputs.answer"}),
            )
        ],
    )
    cards.declare(verify.Service("mlflow-desk", "1.0.0").verified_by([verifier]))
    bundle = pull(cards, "mlflow-desk", tmp_path)

    def judged(name: str, tool: str) -> tuple[ToolCallRecord, list[dict[str, Any]], int]:
        """Judge as a new key ``name`` granted ``tool`` of the Card.

        Returns the call's record, the model's last messages, and how many
        calls reached the server.
        """
        key = wyrd_server.scoped_api_key(
            name, grants({"tool": {"mcp_card_uid": uid, "tool": tool}})
        )
        asked = len(receiver.to("/v1/chat/completions"))
        served = len(receiver.to("/mcp"))
        state = WyrdState.from_path(bundle, WyrdClient(credential=key))
        result = state.run().observe.verify("mlflow-judged", answer="yes")
        [checked] = details(result.execution_id)["outcome"]["requirements"]
        records = checked.get("tool_calls", [])
        assert len(records) == 1, (checked, receiver.to("/mcp")[served:])
        [record] = records
        last = receiver.to("/v1/chat/completions")[asked:][-1].body
        assert [each["function"]["name"] for each in last["tools"]] == CONTROLS
        reached = [
            each for each in receiver.to("/mcp")[served:] if each.body.get("method") == "tools/call"
        ]
        return record, last["messages"], len(reached)

    record, messages, reached = judged("mlflow_exact", "search_runs")
    assert reached == 1
    assert record["tool"] == {"mcp_card_uid": uid, "tool": "search_runs"}, record
    assert record.get("mcp_card") == {
        "kind": "Mcp",
        "name": "mlflow",
        "version": "1.0.0",
        "uid": uid,
    }, record
    assert "error" not in record, record
    assert record["returned_bytes"] > 0, record
    assert MLFLOW_RUN in json.dumps(messages), messages

    refused, messages, reached = judged("mlflow_other", "delete_run")
    assert reached == 0, "a refused call never reaches the server"
    assert refused["tool"] == {"mcp_card_uid": uid, "tool": "search_runs"}, refused
    assert DENIED in refused.get("error", ""), refused
    assert refused["returned_bytes"] == 0, refused
    assert MLFLOW_RUN not in json.dumps(messages), messages


@pytest.mark.usefixtures("policy_desk_bundle")
def test_invalid_optional_citation_keeps_the_judgment() -> None:
    judged = cited("ready")

    assert (judged["outcome"], judged.get("citations", [])) == ("passed", []), judged
    [rejected] = judged["rejected_citations"]
    assert rejected["citation"] == LINE_TWO, rejected
    assert "has no location" in rejected["reason"], rejected


@pytest.mark.usefixtures("policy_desk_bundle")
def test_required_citation_needs_every_reference_accepted() -> None:
    refused = cited("ready", citations_required=True)
    assert (refused["outcome"], refused.get("citations", [])) == ("inconclusive", []), refused
    assert "no accepted citation" in refused["reason"], refused
    assert [each["citation"] for each in refused["rejected_citations"]] == [LINE_TWO]
    empty = cited("empty", citations_required=True)
    assert (empty["outcome"], "rejected_citations" in empty) == ("inconclusive", False), empty

    whole = cited("whole", citations_required=True)
    assert (whole["outcome"], whole["citations"]) == ("passed", [{"slot": "answer"}]), whole
    precise = cited("precise", citations_required=True)
    assert (precise["outcome"], precise["citations"]) == ("passed", [LINE_ONE]), precise
    mixed = cited("mixed", citations_required=True)
    assert (mixed["outcome"], mixed.get("citations", [])) == ("inconclusive", []), mixed
    assert "invalid citation" in mixed["reason"], "one rejected citation refuses the pass"
    assert [each["citation"] for each in mixed["rejected_citations"]] == [LINE_TWO]
    kept = cited("mixed")
    assert (kept["outcome"], kept["citations"]) == ("passed", [LINE_ONE]), kept
    assert [each["citation"] for each in kept["rejected_citations"]] == [LINE_TWO]
    for answer in ("failing", "unsure"):
        judged = cited(answer, citations_required=True)
        assert judged["outcome"] == "inconclusive", judged
        assert "no accepted citation" in judged["reason"], judged
    assert cited("failing")["outcome"] == "failed", "optional citations keep the failed judgment"
    assert cited("empty")["outcome"] == "passed", "optional citations admit an empty list"


@pytest.mark.usefixtures("policy_desk_bundle")
def test_citing_judge_is_asked_for_optional_whole_or_precise_references(
    receiver: Receiver,
) -> None:
    asked = len(receiver.to("/v1/chat/completions"))
    cited("ready")
    cited("ready", citations_required=True)

    schemas = [
        each.body["response_format"]["json_schema"]["schema"]
        for each in receiver.to("/v1/chat/completions")[asked:]
        if "CITING JUDGE" in json.dumps(each.body)
    ]
    assert len(schemas) > 2, "an uncorrected citation is sent back within the turn budget"
    assert all(each == schemas[0] for each in schemas), (
        "requiredness is the engine's, not the model's"
    )
    [schema] = schemas[:1]
    citations = schema["properties"]["citations"]
    assert "minItems" not in citations, citations
    citation = schema["$defs"]["Citation"]
    assert citation["required"] == ["slot", "locator", "quote"], citation
    assert "null" in citation["properties"]["quote"]["type"], citation
    assert schema["$defs"]["SlotName"]["enum"] == ["answer"], "the slots stay narrowed"
    locator = citation["properties"]["locator"]
    assert {"type": "null"} in locator["anyOf"], locator
    assert "uncited" not in json.dumps(schema).lower(), schema


def test_raising_code_check_cannot_pass(desk: WyrdState) -> None:
    result = review(desk, "raise", 50)

    assert requirement(result, "names-the-policy")["outcome"] != "passed"
    assert result.verdict != "passed"


def test_forbidden_code_access_cannot_pass_dependent_work(desk: WyrdState) -> None:
    result = review(desk, "read the host", 50)

    assert step(result, "answer-facts")["status"] == "failed"
    assert requirement(result, "refund-within-limit")["outcome"] != "passed"
    assert result.verdict != "passed"


def test_trace_check_fails_a_guess_and_needs_its_trace(
    fresh_telemetry_providers: None, desk: WyrdState, wyrd_server: WyrdTestServer
) -> None:
    guessed = record_trace(desk, wyrd_server, "guess-policy", "draft-answer", "refunds")

    failed = review(desk, CONFORMING, 50, guessed)
    untraced = review(desk, CONFORMING, 50)

    assert requirement(failed, "policy-looked-up")["outcome"] == "failed"
    assert requirement(untraced, "policy-looked-up")["outcome"] == "inconclusive"
    assert untraced.verdict != "passed"


def test_missing_policy_is_inconclusive(desk: WyrdState) -> None:
    result = desk.run().observe.verify("policy-review", answer={"text": CONFORMING, "refund": 50})

    assert result.verdict == "inconclusive"


def test_malformed_policy_cannot_pass(desk: WyrdState) -> None:
    result = desk.run().observe.verify(
        "policy-review",
        answer={"text": CONFORMING, "refund": 50},
        policy=verify.File(b"not a pdf", format="pdf"),
    )

    assert step(result, "policy-text")["status"] == "failed"
    assert requirement(result, "policy-has-text")["outcome"] != "passed"
    assert result.verdict != "passed"


def test_oversized_policy_is_refused_locally(desk: WyrdState, receiver: Receiver) -> None:
    asked = len(receiver.to("/v1/chat/completions"))

    with pytest.raises(WyrdError) as refused:
        desk.run().observe.verify(
            "policy-review",
            answer={"text": CONFORMING, "refund": 50},
            policy=verify.File(b"%" * 65_537, format="pdf"),
        )

    assert refused.value.code == "WYRD_VERIFICATION_413_INPUT_TOO_LARGE"
    assert len(receiver.to("/v1/chat/completions")) == asked, "nothing ran"


def test_submitted_review_is_judged_in_the_background(
    desk: WyrdState, policy_desk_key: str
) -> None:
    execution = desk.run().observe.submit(
        "policy-review", answer={"text": CONFORMING, "refund": 500}, policy=verify.File(POLICY)
    )
    assert isinstance(execution, verify.Execution)

    resumed = verify.Execution.connect(
        execution.id,
        WyrdClient(credential=policy_desk_key, workload_uid=str(desk.root_ref.uid)),
    )
    result = resumed.wait(WAIT_SECONDS)
    status = resumed.status()

    assert status["status"] == "completed"
    assert status["result"]["execution_id"] == execution.id
    assert "error" not in status
    assert result.verdict == "failed"
    assert requirement(result, "refund-within-limit")["outcome"] == "failed"


def test_trace_evidence_keeps_whole_trace_and_waits_when_submitted(
    fresh_telemetry_providers: None, desk: WyrdState, wyrd_server: WyrdTestServer
) -> None:
    whole = record_whole_trace(desk, wyrd_server)
    assert desk.run().observe.verify("whole-trace", trace=whole).verdict == "passed"

    [unlanded] = desk.run().observe.verify("whole-trace", trace=secrets.token_hex(16)).requirements
    assert unlanded["outcome"] == "inconclusive"
    assert "not yet landed" in unlanded["reason"]

    late = secrets.token_hex(16)
    execution = desk.run().observe.submit("whole-trace", trace=late)
    assert isinstance(execution, verify.Execution)
    deadline = time.monotonic() + WAIT_SECONDS
    while True:
        try:
            state = execution.status()
        except WyrdError as error:
            assert error.code == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND", error
        else:
            if state["status"] == "retrying":
                break
            assert state["status"] in ("pending", "running"), state
        assert time.monotonic() < deadline, "the absent trace never retried"
        time.sleep(0.1)
    assert state["error"]["code"] == "evidence_unavailable"
    record_whole_trace(desk, wyrd_server, late)

    result = execution.wait(WAIT_SECONDS)
    assert result.verdict == "passed"
    assert execution.status()["result"]["execution_id"] == execution.id


def test_every_format_extracts_its_locked_output(desk: WyrdState) -> None:
    evidence = FIXTURES / "cards/verifier_building_blocks/samples"
    for name, expected in DOCUMENTS.items():
        result = desk.run().observe.verify("document-formats", verify.File(evidence / name))

        assert step(result, "read")["output"] == expected, name
        assert requirement(result, "extracted")["outcome"] == "passed", name


def test_file_inputs_use_shared_uploads(desk: WyrdState, wyrd_server: WyrdTestServer) -> None:
    path = FIXTURES / "cards/verifier_building_blocks/samples/sample.csv"
    in_memory = b"a,b\n3,4"
    for file, rows in [
        (verify.File(path), [["a", "b"], ["1", "2"]]),
        (verify.File(in_memory, format="csv"), [["a", "b"], ["3", "4"]]),
    ]:
        result = desk.run().observe.verify("document-formats", file)
        assert step(result, "read")["output"] == {"format": "csv", "rows": rows}

    for content in [path.read_bytes(), in_memory]:
        planned = httpx.post(
            f"{wyrd_server.base_url}/v1/tenants/{wyrd_server.tenant_slug}/verification/evidence",
            headers={"x-wyrd-access-token": f"Bearer {wyrd_server.access_token()}"},
            json={
                "files": [
                    {"sha256": hashlib.sha256(content).hexdigest(), "size_bytes": len(content)}
                ]
            },
        )
        assert planned.status_code == 200, planned.text
        assert planned.json()["uploads"] == []


def test_stored_evidence_readback_uses_canonical_records(desk: WyrdState) -> None:
    content = b"a,b\n5,6"
    execution = desk.run().observe.submit("document-formats", verify.File(content, format="csv"))
    assert isinstance(execution, verify.Execution)

    result = execution.wait(WAIT_SECONDS)
    status = execution.status()

    assert status["result"]["execution_id"] == execution.id
    assert status["result"]["outcome"]["verdict"] == result.verdict
    assert list(execution.details()["outcome"]["evidence"].values()) == [
        {
            "kind": "file",
            "sha256": hashlib.sha256(content).hexdigest(),
            "size_bytes": len(content),
            "format": "csv",
        }
    ]


def test_failed_reader_leaves_its_dependents_inconclusive(isolated_desk: WyrdState) -> None:
    # PROVIDER-DOWN runs last: its failure starts the deployment's cooldown.
    for marker in ("OFF-SCHEMA", "SLOW-READER", "PROVIDER-DOWN"):
        result = review(isolated_desk, f"{marker}: refunds follow our policy.", 50)

        rules = step(result, "refund-rules")
        assert rules["status"] == "failed", (marker, rules)
        assert rules.get("reason"), f"{marker}: the failure says why"
        assert step(result, "answer-facts")["status"] == "skipped", marker
        for id in ("limit-found", "refund-within-limit", "follows-policy"):
            assert requirement(result, id)["outcome"] == "inconclusive", (marker, id)
        assert result.verdict == "inconclusive", marker


def test_failed_code_step_leaves_its_assertion_inconclusive(desk: WyrdState) -> None:
    for text in ("fail the facts", "spin the facts"):
        result = review(desk, text, 50)

        facts = step(result, "answer-facts")
        assert facts["status"] == "failed", (text, facts)
        assert facts.get("reason"), f"{text}: the failure says why"
        assert requirement(result, "refund-within-limit")["outcome"] == "inconclusive", text
        assert result.verdict != "passed", text


def test_trace_check_judges_span_order_and_attributes(
    fresh_telemetry_providers: None, desk: WyrdState, wyrd_server: WyrdTestServer
) -> None:
    drafted_first = record_trace(desk, wyrd_server, "draft-answer", "lookup-policy", "refunds")
    shipping = record_trace(desk, wyrd_server, "lookup-policy", "draft-answer", "shipping")

    for trace_id, expected in (
        (drafted_first, ["failed", "failed", "passed"]),
        (shipping, ["passed", "passed", "failed"]),
    ):
        result = review(desk, CONFORMING, 50, trace_id)

        judged = [
            requirement(result, id)["outcome"]
            for id in ("policy-looked-up", "answer-drafted-after-lookup", "lookup-read-refunds")
        ]
        assert judged == expected, trace_id
        assert result.verdict == "failed"


def test_invalid_judge_verdicts_are_inconclusive(desk: WyrdState) -> None:
    result = review(desk, "JUDGE-MALFORMED: refunds follow our policy.", 50)
    judged = requirement(result, "follows-policy")
    assert judged["outcome"] == "inconclusive", judged
    assert result.verdict == "inconclusive"

    foreign = requirement(
        review(desk, "JUDGE-FOREIGN-CITE: refunds follow our policy.", 50), "follows-policy"
    )
    assert (foreign["outcome"], foreign.get("citations", [])) == ("passed", []), foreign
    [rejected] = foreign["rejected_citations"]
    assert rejected["citation"] == {"slot": "answer", "locator": {"json_pointer": "/note"}}
    assert "has no location" in rejected["reason"], rejected
    malformed = requirement(review(desk, "JUDGE-MALFORMED", 50), "follows-policy")
    assert "WYRD_AGENT_422_STRUCTURED_INVALID" in malformed["reason"], malformed
    assert "not a verdict" not in malformed["reason"], malformed


def test_judge_repairs_an_invalid_verdict(desk: WyrdState, receiver: Receiver) -> None:
    result = review(desk, "JUDGE-REPAIRED: refunds follow our policy.", 50)

    judged = requirement(result, "follows-policy")
    assert (judged["outcome"], judged["citations"]) == ("passed", ANSWER_TEXT), judged
    asked = [
        text
        for text in map(json.dumps, (each.body for each in receiver.to("/v1/chat/completions")))
        if "JUDGE-REPAIRED" in text and "Rules:" in text
    ]
    assert len(asked) == 2 and "was not accepted" in asked[1], asked


def test_code_check_fails_with_citations_and_is_inconclusive_otherwise(desk: WyrdState) -> None:
    failed = review(desk, "Refunds are fine.", 50)
    named = requirement(failed, "names-the-policy")
    assert (named["outcome"], named.get("citations")) == ("failed", ANSWER_TEXT)
    assert failed.verdict == "failed"

    foreign = requirement(review(desk, "CODE-FOREIGN-CITE", 50), "names-the-policy")
    assert (foreign["outcome"], foreign.get("citations", [])) == ("passed", []), foreign
    [rejected] = foreign["rejected_citations"]
    assert rejected["reason"] == "slot receipt is not evidence this check reaches", rejected

    for text in ("CODE-MALFORMED", "CODE-FORBIDDEN", "CODE-SPIN"):
        result = review(desk, text, 50)

        named = requirement(result, "names-the-policy")
        assert named["outcome"] == "inconclusive", (text, named)
        assert named["reason"], f"{text}: it says why"
        assert result.verdict != "passed", text


def test_hosted_tools_need_the_tool_and_domain_grants(
    policy_desk_bundle: Path, wyrd_server: WyrdTestServer, receiver: Receiver
) -> None:
    for name, extra, allowed, query_denial in (
        ("all_tools", ["tool:invoke", "cards:read", "bifrost_query:read"], TOOLS, DENIED),
        ("no_tool_grant", ["cards:read", "bifrost_query:read"], (), DENIED),
        (
            "no_domain_grant",
            ["tool:invoke", "cards:read"],
            (TOOLS[0], TOOLS[2]),
            DENIED,
        ),
    ):
        key = wyrd_server.scoped_api_key(name, [*VERIFIES, *extra])
        result = investigate(policy_desk_bundle, WyrdClient(credential=key), name)
        assert_tools(result, receiver, name, allowed, query_denial)
    key = wyrd_server.scoped_api_key("card_tool_only", grants({"tool": TOOLS[0]}))
    result = investigate(policy_desk_bundle, WyrdClient(credential=key), "card_tool_only")
    assert_tools(result, receiver, "card_tool_only", (TOOLS[0],))


def test_delegated_tools_keep_the_narrower_authority(
    policy_desk_bundle: Path, wyrd_server: WyrdTestServer, receiver: Receiver
) -> None:
    subject = WyrdClient(credential=wyrd_server.scoped_api_key("tool_subject", grants("all")))
    actor = rooted(
        wyrd_server.scoped_api_key("tool_delegate", grants({"tool": TOOLS[0]})), "policy-desk"
    )
    delegated = actor.on_behalf_of(subject.access_token(), audience="wyrd")

    result = investigate(policy_desk_bundle, delegated, "delegated")

    assert_tools(result, receiver, "delegated", (TOOLS[0],))
    wyrd_server.flush_bifrost()
    attributed = Bifrost(client=client_of(wyrd_server)).sql(
        "SELECT sub_principal_id, act_principal_id "
        "FROM bifrost.verification.results WHERE execution_id = $1",
        [result.execution_id],
        model=Attribution,
    )
    assert attributed == [
        Attribution(
            sub_principal_id=principal_id("tool_subject"),
            act_principal_id=principal_id("tool_delegate"),
        )
    ]


NOTES_CITED = [{"slot": "notes", "locator": {"json_pointer": f"/{OVER}"}}]
"""The ``evidence-reduction`` check's one citation: the pinned note over the limit."""

NESTED_READS = ["fs.list", *["fs.read"] * 20, "fs.search"]
"""The tools the ``REDUCE`` program awaits, in start order."""


def notes() -> dict[str, str]:
    """The twenty ``evidence-reduction`` notes: 4 KiB or more each, only ``OVER`` over the limit."""
    names = [f"n{index:02}" for index in range(1, 21)]
    return {
        name: f"{name} {'OVER-LIMIT' if name == OVER else 'within'}: "
        + f"refund {name} kept. " * 300
        for name in names
    }


def recipients(calls: list[ToolCallRecord]) -> list[tuple[str, ToolId]]:
    """Each of ``calls`` as its recipient and tool, in start order."""
    return [(call["recipient"], call["tool"]) for call in calls]


def assert_reduced(result: verify.VerificationResult[Any]) -> None:
    """Assert ``result`` judged the notes through one model-visible ``code.run`` per Agent.

    The step names the note over the limit; the check fails citing the pinned
    note with the same hits as data. Each Agent's records are one
    model-directed ``code.run`` and the program's code-directed calls, every
    one returning output, read from the execution's details.
    """
    assert result.verdict == "failed", result.requirements
    judged = requirement(result, "within-limit")
    assert (judged["outcome"], judged["citations"]) == ("failed", NOTES_CITED), judged
    data = judged["data"]
    assert (data.hits if isinstance(data, Hits) else data["hits"]) == [OVER], data
    described = details(result.execution_id)["outcome"]
    assert "notes" in described["evidence"], "the citation names pinned evidence"
    [prepared] = [each for each in described["steps"] if each["id"] == "over-limit"]
    [checked] = [each for each in described["requirements"] if each["id"] == "within-limit"]
    assert (prepared["status"], prepared.get("output")) == ("succeeded", {"hits": [OVER]})
    expected = [("model", "code.run"), *(("code", tool) for tool in NESTED_READS)]
    for calls in (prepared["tool_calls"], checked["tool_calls"]):
        assert recipients(calls) == expected
        for call in calls:
            assert "error" not in call, call
            assert len(call["output_sha256"]) == 64 and call["returned_bytes"] > 0, call
        assert all(call["returned_bytes"] >= 4096 for call in calls if call["tool"] == "fs.read")


def test_code_mode_reduces_evidence_and_preserves_citations(
    policy_desk_bundle: Path, wyrd_server: WyrdTestServer, receiver: Receiver
) -> None:
    key = wyrd_server.scoped_api_key(
        "code_reducer",
        [
            *VERIFIES,
            "verifier:read",
            "executions:read",
            "tool:invoke",
            "cards:read",
            "bifrost_query:read",
        ],
    )
    observe = WyrdState.from_path(policy_desk_bundle, WyrdClient(credential=key)).run().observe

    assert_reduced(observe.verify("evidence-reduction", mode="CODE", notes=notes()))
    turns = [json.dumps(each.body) for each in receiver.to("/v1/chat/completions")]
    assert not any("REDUCE-" in turn and "kept." in turn for turn in turns), (
        "no note reaches the model"
    )
    typed = observe.verify_typed("evidence-reduction", Hits, mode="CODE", notes=notes())
    assert requirement(typed, "within-limit")["data"] == Hits(hits=[OVER])
    assert_reduced(typed)
    execution = observe.submit("evidence-reduction", mode="CODE", notes=notes())
    assert isinstance(execution, verify.Execution)
    waited = execution.wait(WAIT_SECONDS)
    assert_reduced(waited)
    assert_reduced(execution.wait_typed(WAIT_SECONDS, Hits))
    assert execution.status()["result"]["outcome"]["requirements"] == waited.requirements
    described = execution.details()["outcome"]
    kept = retained(wyrd_server, waited.execution_id)
    assert (kept["requirements"], kept["steps"]) == (described["requirements"], described["steps"])

    denied = f"query {DENIED} repaired True"
    for name, extra, children, printed in (
        (
            "NESTED no_domain_grant",
            ["tool:invoke", "cards:read"],
            [(TOOLS[0], True), (TOOLS[1], False), (TOOLS[0], True)],
            denied,
        ),
        (
            "NESTED all_tools",
            ["tool:invoke", "cards:read", "bifrost_query:read"],
            [(TOOLS[0], True), (TOOLS[1], True)],
            "query allowed repaired False",
        ),
    ):
        key = wyrd_server.scoped_api_key(name.lower().replace(" ", "_"), [*VERIFIES, *extra])
        investigated = step(
            investigate(policy_desk_bundle, WyrdClient(credential=key), name), "investigate"
        )
        assert investigated["status"] == "succeeded", (name, investigated)
        calls = investigated["tool_calls"]
        assert [(call["recipient"], call["tool"], "error" not in call) for call in calls] == [
            ("model", TOOLS[2], True),
            *(("code", tool, allowed) for tool, allowed in children),
        ], name
        for call in calls:
            if "error" in call:
                assert DENIED in call["error"], (name, call)
                assert (call.get("output_sha256"), call["returned_bytes"]) == (None, 0), name
        turn = next(
            body
            for body in (json.dumps(each.body) for each in receiver.to("/v1/chat/completions"))
            if name in body and '"role": "tool"' in body
        )
        assert printed in turn, (name, turn)
        assert "document-formats" not in turn, f"{name}: a nested Card read never reaches the model"


def test_custom_verdict_data_survives_readback(
    desk: WyrdState, wyrd_server: WyrdTestServer
) -> None:
    assert_scored(scored_review(desk).requirements)
    execution = submit_scored(desk)
    waited = execution.wait(WAIT_SECONDS)
    assert_scored(waited.requirements)
    status = execution.status()
    assert status["result"]["outcome"]["requirements"] == waited.requirements

    assert (
        retained(wyrd_server, waited.execution_id)["requirements"]
        == execution.details()["outcome"]["requirements"]
    )

    for marker, data in EXACT_DATA.items():
        text = f"{marker} refunds"
        assert requirement(scored_review(desk, text), "well-formed")["data"] == data, marker
        execution = submit_scored(desk, text)
        waited = execution.wait(WAIT_SECONDS)
        assert requirement(waited, "well-formed")["data"] == data, marker
        status = execution.status()
        assert status["result"]["outcome"]["requirements"] == waited.requirements, marker
        assert (
            retained(wyrd_server, waited.execution_id)["requirements"]
            == execution.details()["outcome"]["requirements"]
        ), marker


def retained(wyrd_server: WyrdTestServer, execution_id: str) -> dict[str, Any]:
    """The retained output of ``execution_id``, read back from Bifrost after publishing."""
    wyrd_server.flush_bifrost()
    [row] = Bifrost(client=client_of(wyrd_server)).sql(
        "SELECT to_json(output) AS output FROM bifrost.verification.execution_outputs WHERE execution_id = $1",
        [execution_id],
        model=RetainedOutput,
    )
    return json.loads(row.output)


def deep(containers: int) -> object:
    """A ``tree`` that, inside its data object, nests ``containers`` containers."""
    tree: object = "s3cr3t"
    for _ in range(containers - 1):
        tree = [tree]
    return tree


EXACT_DATA = {
    "EXACT-BYTES": {"score": 0.5, "category": "é" * 32_000 + '\n"\u0001' + "x" * 1_499},
    "EXACT-WIDE": {"score": 0.5, "category": "format", "tree": [0] * 32_747},
    "DEEP-16": {"score": 0.5, "category": "format", "tree": deep(16)},
}
"""The ``well-formed`` code check's data at its inclusive bounds, by answer marker."""


def test_invalid_custom_verdict_data_is_inconclusive(desk: WyrdState) -> None:
    for marker in ("BAD-DATA", "HUGE-DATA"):
        result = scored_review(desk, f"{marker} refunds")
        for id in ("helpful", "well-formed"):
            refused = requirement(result, id)
            assert refused["outcome"] == "inconclusive", (marker, refused)
            assert "data" not in refused, (marker, id)
            assert "high" not in refused["reason"] and "xxxx" not in refused["reason"]
        assert requirement(result, "tally-counted")["data"] == {"words": 2}, marker
        assert result.verdict == "inconclusive"

    for marker in (
        "MISSING-DATA",
        "NULL-DATA",
        "EXTRA-DATA",
        "EXTRA-FIELD",
        "OVER-BYTES",
        "OVER-WIDE",
        "DEEP-17",
    ):
        result = scored_review(desk, f"{marker} refunds")
        refused = requirement(result, "well-formed")
        assert refused["outcome"] == "inconclusive", (marker, refused)
        assert "data" not in refused, marker
        assert "s3cr3t" not in refused["reason"] and "xxxx" not in refused["reason"], marker
        assert requirement(result, "helpful")["data"] == SCORED_DATA["helpful"], marker
        assert requirement(result, "tally-counted")["data"] == {"words": 2}, marker

    result = scored_review(desk, "ENVELOPE-DATA refunds")
    refused = requirement(result, "plainly-checked")
    assert refused["outcome"] == "inconclusive", refused
    assert "data" not in refused
    assert "s3cr3t" not in refused["reason"]
    assert requirement(result, "well-formed")["data"] == {"score": 0.5, "category": "format"}


def test_custom_verdict_data_is_typed_on_return(desk: WyrdState) -> None:
    expected = {
        "helpful": Score(score=0.9, category="refund"),
        "well-formed": Score(score=0.5, category="format"),
        "tally-counted": Tally(words=4),
    }

    def assert_typed(requirements: list[RequirementResult[Scored]]) -> None:
        by_id = {each["id"]: each for each in requirements}
        assert by_id["polite"].get("data") is None
        assert {id: by_id[id]["data"].root for id in expected} == expected

    direct = desk.run().observe.verify_typed("scored-review", Scored, answer={"text": SCORED_TEXT})
    assert_typed(direct.requirements)
    assert isinstance(requirement(scored_review(desk), "helpful")["data"], dict)
    execution = submit_scored(desk)
    assert_typed(execution.wait_typed(WAIT_SECONDS, Scored).requirements)
    assert_typed(execution.status_typed(Scored)["result"]["outcome"]["requirements"])

    with pytest.raises(WyrdError) as slot:
        desk.run().observe.verify_typed("scored-review", Scored, data_type={"text": "x"})
    assert slot.value.code == "WYRD_VERIFICATION_400_INPUT_INVALID"


def test_verification_decisions_and_details_are_separate_reads(
    desk: WyrdState, receiver: Receiver
) -> None:
    direct = desk.run().observe.verify_typed("scored-review", Scored, answer={"text": SCORED_TEXT})
    for each in direct.requirements:
        assert "check" not in each and "provenance" not in each, each
    assert not hasattr(direct, "steps") and not hasattr(direct, "evidence")
    judged = len(receiver.to("/v1/chat/completions"))

    execution = verify.Execution.connect(direct.execution_id)
    assert execution.wait_typed(WAIT_SECONDS, Scored).requirements == direct.requirements
    described = execution.details_typed(Scored)

    assert (described["execution_id"], described["outcome"]["verdict"]) == (
        direct.execution_id,
        direct.verdict,
    )
    assert described["verifier"]["name"] == direct.verifier.name
    assert [
        {key: value for key, value in each.items() if key not in ("check", "provenance")}
        for each in described["outcome"]["requirements"]
    ] == direct.requirements
    checks = {each["id"]: each["check"] for each in described["outcome"]["requirements"]}
    assert checks["on-topic"]["kind"] == "agent", checks["on-topic"]
    assert isinstance(checks["on-topic"]["agent"], dict), "the inline Agent is kept as authored"
    on_topic = next(
        each for each in described["outcome"]["requirements"] if each["id"] == "on-topic"
    )
    assert on_topic["provenance"]["kind"] == "agent", on_topic
    [tally] = described["outcome"]["steps"]
    assert (tally["id"], tally["status"]) == ("tally", "succeeded")
    assert described["outcome"]["evidence"]["answer"] == {
        "kind": "json",
        "value": {"text": SCORED_TEXT},
    }
    assert len(receiver.to("/v1/chat/completions")) == judged, "details judge nothing again"


def test_typed_verdict_data_mismatch_keeps_original_result(
    desk: WyrdState, receiver: Receiver
) -> None:
    def assert_mismatch(raised: pytest.ExceptionInfo[WyrdError]) -> None:
        assert raised.value.code == "WYRD_SDK_422_VERIFICATION_DATA_INVALID"
        assert raised.value.details == {"requirement": "helpful", "path": ""}
        assert "refund" not in raised.value.message

    with pytest.raises(WyrdError) as direct:
        desk.run().observe.verify_typed("scored-review", Numbers, answer={"text": SCORED_TEXT})
    assert_mismatch(direct)
    execution = submit_scored(desk)
    ordinary = execution.wait(WAIT_SECONDS)
    judged = scored_calls(receiver)
    with pytest.raises(WyrdError) as waited:
        execution.wait_typed(WAIT_SECONDS, Numbers)
    assert_mismatch(waited)
    with pytest.raises(WyrdError) as status:
        execution.status_typed(Numbers)
    assert_mismatch(status)

    assert execution.status()["result"]["outcome"]["requirements"] == ordinary.requirements
    assert_scored(ordinary.requirements)
    assert scored_calls(receiver) == judged, "nothing is judged again"


CORRUPT_PDF = b"%PDF-1.7\nnot a document"
"""Bytes a ``.pdf`` name claims but the extractor refuses."""


def tree(root: Path, files: dict[str, str | bytes]) -> Path:
    """Write ``files`` under ``root`` by relative path and return ``root``."""
    for relative, content in files.items():
        target = root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, str):
            target.write_text(content)
        else:
            target.write_bytes(content)
    return root


def inventory(cards: Cards, ref: CardRef) -> dict[str, int]:
    """Every file ``ref`` holds, by relative path, with its size."""
    return {
        str(each["relative_path"]): cast("int", each["size_bytes"])
        for each in cards.list_artifacts(ref)
    }


def snapshot(root: Path) -> dict[str, bytes]:
    """Every file under ``root`` with its bytes."""
    return {
        str(path.relative_to(root)): path.read_bytes() for path in root.rglob("*") if path.is_file()
    }


INVALID = "WYRD_LOADER_400_INVALID_ENVELOPE"
"""The stable code of an upload the loader refuses before declaring anything."""

VALIDATION = "WYRD_SPEC_400_VALIDATION"
"""The stable code of a refusal the caller repairs by the rule in its details."""

HANDBOOK = {"type": "str", "value": "handbook"}
"""An authored ``spec.metadata`` value, in its tagged non-secret form."""


def pinned_upload(name: str) -> dict[str, str]:
    """The metadata uploading ``name`` at version 1.0.0."""
    return {"name": name, "version": "1.0.0"}


def refusal(call: Callable[[], object]) -> tuple[str, object]:
    """The code and details of the ``WyrdError`` ``call`` raises."""
    with pytest.raises(WyrdError) as refused:
        call()
    return refused.value.code, refused.value.details


def refused_upload(call: Callable[[], object]) -> tuple[str, str]:
    """The code of the ``WyrdError`` an upload ``call`` raises, with its first diagnostic's code or its rule."""
    code, details = refusal(call)
    found = cast("dict[str, Any]", details)
    return code, found["diagnostics"][0]["code"] if "diagnostics" in found else found["rule"]


def test_artifact_upload_preserves_files_and_versions(cards: Cards, tmp_path: Path) -> None:
    single = tree(tmp_path / "single", {"notes.txt": "one\n", "ignored.txt": "sibling\n"})

    ref = cards.upload_artifact(single / "notes.txt", pinned_upload("upload-notes"))

    assert (ref.kind, ref.name, ref.version) == (CardKind.Artifact, "upload-notes", "1.0.0")
    assert ref.uid is not None
    assert inventory(cards, ref) == {"notes.txt": 4}
    card = cards.get(ref)
    assert card.status is not None and card.status["phase"] == "active", card.status
    assert card.spec["artifact_kind"] == "file"

    files: dict[str, str | bytes] = {
        "card.json": '{"not": "an envelope"}',
        "nested/deep/data.bin": bytes(range(256)),
        "policy.pdf": CORRUPT_PDF,
    }
    collection = tree(tmp_path / "collection", files)
    authored = {
        **pinned_upload("upload-collection"),
        "labels": {"team": "support"},
        "annotations": {"acme.com/owner": "refund-desk"},
    }
    spec = {"artifact_kind": "policies", "metadata": {"source": HANDBOOK}}
    ref = cards.upload_artifact(collection, authored, spec=spec)
    assert inventory(cards, ref) == {path: len(content) for path, content in files.items()}
    held = cards.get(ref)
    assert (held.spec["artifact_kind"], held.spec["metadata"]) == ("policies", spec["metadata"])
    assert held.metadata["labels"] == {"team": "support"}, held.metadata
    assert held.metadata["annotations"]["acme.com/owner"] == "refund-desk", held.metadata
    pulled = cards.pull(ref, tmp_path / "pulled").destination
    [data] = list(pulled.rglob("data.bin"))
    assert snapshot(data.parents[2]) == {
        path: (content.encode() if isinstance(content, str) else content)
        for path, content in files.items()
    }

    again = cards.upload_artifact(collection, authored, spec=spec)
    assert again == ref, "an unchanged upload of a pinned version is the same Card"
    (collection / "policy.pdf").write_bytes(CORRUPT_PDF + b"!")
    assert refusal(lambda: cards.upload_artifact(collection, authored, spec=spec))[0] == (
        "WYRD_REGISTRY_409_SPEC_DRIFT"
    )
    bumped = cards.upload_artifact(
        collection, {"name": "upload-collection"}, version_bump=VersionBump.Patch, spec=spec
    )
    assert bumped.version == "1.0.1"
    assert inventory(cards, bumped)["policy.pdf"] == len(CORRUPT_PDF) + 1

    (tmp_path / "link.txt").symlink_to(single / "notes.txt")
    (tmp_path / "empty").mkdir()
    refused = {
        name: refused_upload(
            lambda source=source, kind=kind, name=name: cards.upload_artifact(
                source, pinned_upload(name), spec={"artifact_kind": kind}
            )
        )
        for name, source, kind in (
            ("blank-kind-upload", single / "notes.txt", " "),
            ("linked-upload", tmp_path / "link.txt", "file"),
            ("missing-upload", tmp_path / "missing.txt", "file"),
            ("empty-upload", tmp_path / "empty", "file"),
        )
    }
    assert refused == {
        "blank-kind-upload": ("WYRD_SPEC_400_VALIDATION", "artifact_kind"),
        "linked-upload": (VALIDATION, "artifact_source_regular"),
        "missing-upload": (INVALID, "WYRD_LOADER_400_IO"),
        "empty-upload": (VALIDATION, "artifact_source_empty"),
    }
    for name in refused:
        assert not cards.list(kind="Artifact", name=name).refs, name

    offline = Cards(WyrdClient(server_url="http://127.0.0.1:9", credential="unused"))
    for metadata, field in (
        ({"name": "Not A Name", "version": "1.0.0"}, "metadata.name"),
        ({"name": "upload-bump", "bump": "patch"}, "metadata.bump"),
        ({"name": "upload-extra", "colour": "red"}, "metadata"),
    ):
        code, details = refusal(lambda metadata=metadata: offline.upload_artifact(single, metadata))
        assert (code, cast("dict[str, object]", details)["field"]) == (
            "WYRD_SPEC_400_VALIDATION",
            field,
        ), "a caller mistake is refused before any request"


def test_artifact_upload_publishes_documents_unparsed(cards: Cards, tmp_path: Path) -> None:
    files: dict[str, str | bytes] = {
        "handbook.md": "# Handbook\nEscalate to the duty lead.\n",
        "nested/rates.csv": "tier,days\nstandard,30\n",
        "logo.bin": b"\x00\x01opaque",
        "extracted/notes.md.json": '{"authored": "by hand"}',
    }
    source = tree(tmp_path / "source", files)
    before = snapshot(source)
    spec = {"artifact_kind": "file", "metadata": {"source": HANDBOOK}}

    ref = cards.upload_artifact(source, pinned_upload("document-handbook"), spec=spec)

    assert snapshot(source) == before, "the source tree is never written"
    exact = {path: len(content) for path, content in files.items()}
    assert inventory(cards, ref) == exact, "only the originals, hand-made JSON included"
    assert cards.get(ref).spec["metadata"] == {"source": HANDBOOK}, "no report is added"
    extract: dict[str, Any] = {"extract": True}
    with pytest.raises(TypeError, match="extract"):
        cards.upload_artifact(source, pinned_upload("document-extracted"), **extract)
    assert cards.list(kind="Artifact", name="document-extracted").refs == [], "nothing is published"

    uploaded = cli.artifact_upload(source, name="cli-handbook", version="1.0.0")
    assert uploaded.version == "1.0.0"
    assert cards.get(uploaded).spec == {"artifact_kind": "file"}, "no report is added"
    listed = cli.artifact_files(name="cli-handbook", version="1.0.0")
    assert {each["relative_path"]: each["size_bytes"] for each in listed["artifacts"]} == exact
    (source / "handbook.md").write_text("# Handbook\nEscalate to the director.\n")
    changed = refusal(lambda: cli.artifact_upload(source, name="cli-handbook", version="1.0.0"))
    assert changed[0] == "WYRD_REGISTRY_409_SPEC_DRIFT", "changed bytes are a new version"


def test_uploaded_artifacts_are_reused_by_service_judges(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    marker = f"MARKER-{secrets.token_hex(8)}"
    source = tree(
        tmp_path / "handbook",
        {
            "handbook.md": f"# Staff handbook\nOutages escalate with code {marker}.\n",
            "rota.txt": "never mounted\n",
        },
    )
    handbook = cards.upload_artifact(source, pinned_upload("staff-handbook"))
    assert set(inventory(cards, handbook)) == {"handbook.md", "rota.txt"}
    configure_gateway(WyrdClient())
    declare(cards, "cards/uploaded_artifacts/handbook-desk.yaml")
    bundle = pull(cards, "handbook-desk", tmp_path / "desk")
    key = wyrd_server.scoped_api_key("handbook_judge", grants({"tool": "fs.read"}))
    state = WyrdState.from_path(bundle, WyrdClient(credential=key))
    asked = len(receiver.to("/v1/chat/completions"))
    try:
        results = [
            state.run().observe.verify(verifier, question="How do outages escalate?")
            for verifier in ("handbook-review", "handbook-audit")
        ]
    finally:
        state.shutdown()

    for result in results:
        assert result.verdict == "passed", result.requirements
        judged = requirement(result, "handbook-answers")
        assert marker in judged["reason"]
        [citation] = judged.get("citations", [])
        assert citation["slot"].startswith("attachment_"), citation
        assert "lines" in (citation.get("locator") or {}), citation
    judges = [
        each.body
        for each in receiver.to("/v1/chat/completions")[asked:]
        if "HANDBOOK JUDGE" in json.dumps(each.body)
    ]
    assert len(judges) == 4, "each judge reads once and then answers"
    for body in judges:
        assert [tool["function"]["name"] for tool in body["tools"]] == CONTROLS
        assert marker not in json.dumps(body["messages"][0]), "only fs.read shows the marker"
    assert not any("rota" in json.dumps(body) for body in judges), "unselected files stay out"


class Probe:
    """A checked-in Service whose ``<service>-check`` Verifier's Agent plays a scripted list of file tool calls.

    The local model makes one scripted call per turn and answers every tool
    result, so each journey reads exactly what the real tools returned.
    """

    def __init__(
        self,
        cards: Cards,
        server: WyrdTestServer,
        home: Path,
        service: str,
        granted: str | dict[str, object] = "all",
    ) -> None:
        """Register ``cards/artifact_workspaces/<service>.yaml`` and run it as a key granted ``granted`` tools."""
        configure_gateway(WyrdClient())
        declare(cards, f"cards/artifact_workspaces/{service}.yaml")
        bundle = pull(cards, service, home)
        self.role = service.replace("-", "_")
        key = server.scoped_api_key(self.role, grants(granted))
        self.verifier = f"{service}-check"
        self.state = WyrdState.from_path(bundle, WyrdClient(credential=key))
        self.bundle = bundle
        self.fresh = lambda: WyrdState.from_path(bundle, WyrdClient(credential=key))

    def play(self, *script: tuple[str, Mapping[str, object]]) -> tuple[list[Any], StepResult]:
        """Run ``script`` and return each call's tool result beside the step record."""
        calls = [{"tool": tool, "arguments": arguments} for tool, arguments in script]
        result = self.state.run().observe.verify(self.verifier, script=calls)
        probe = step(result, "probe")
        assert probe["status"] == "succeeded", probe
        output = cast("dict[str, Any]", probe.get("output"))
        return output["results"], probe


def referenced(items: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """``items`` with the evidence reference each carries removed, asserting every one has one."""
    for item in items:
        assert item.pop("reference").startswith("ref-"), item
    return items


def lines(read: dict[str, Any]) -> list[tuple[int, str]]:
    """Each unit of an ``fs.read`` result as its line number and text."""
    return [(unit["locator"]["lines"]["start"], unit["text"]) for unit in read["units"]]


def hits(found: dict[str, Any]) -> list[tuple[str, int]]:
    """Each ``fs.search`` match as its path and line number."""
    return [(hit["path"], hit["locator"]["lines"]["start"]) for hit in found["matches"]]


def tools_called(record: StepResult) -> list[ToolId]:
    """The tools ``record``'s Agent called, in call order."""
    return [call["tool"] for call in record.get("tool_calls", [])]


def recorded_codes(record: StepResult) -> list[str]:
    """The error codes ``record`` keeps for its failed tool calls, in call order."""
    return [call["error"].split(":")[0] for call in record.get("tool_calls", []) if "error" in call]


def test_artifact_workspace_selects_files_and_directories(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path: Path
) -> None:
    source = tree(
        tmp_path / "source",
        {
            "docs/guide.md": "# Guide\nfirst release\n",
            "docs/deep/notes.txt": "nested\n",
            "docs-old/stale.txt": "sibling prefix\n",
            "policy.pdf": CORRUPT_PDF,
            "blob.bin": bytes(range(256)),
            "unselected.txt": "x" * 100_000,
        },
    )
    cards.upload_artifact(source, pinned_upload("workspace-library"))
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "library-desk")

    [listed, read, nested] = probe.play(
        ("fs.list", {"path": "/inputs"}),
        ("fs.read", {"path": "/inputs/guide.md"}),
        ("fs.read", {"path": "/inputs/docs/deep/notes.txt"}),
    )[0]

    assert {each["path"]: each["size_bytes"] for each in listed["files"]} == {
        "/inputs/guide.md": 22,
        "/inputs/docs/guide.md": 22,
        "/inputs/docs/deep/notes.txt": 7,
        "/inputs/policy.pdf": len(CORRUPT_PDF),
        "/inputs/blob.bin": 256,
    }
    assert lines(read) == [(1, "# Guide"), (2, "first release")]
    assert lines(nested) == [(1, "nested")]
    assert [len(each["sources"]) for each in listed["files"]] == [1] * 5

    (source / "docs/guide.md").write_text("# Guide\nsecond release\n")
    cards.upload_artifact(source, {"name": "workspace-library", "version": "1.0.1"})
    [read] = probe.play(("fs.read", {"path": "/inputs/guide.md"}))[0]
    assert lines(read)[1] == (2, "first release"), "a new version never retargets the pin"


def tool_refusal(result: dict[str, Any]) -> tuple[object, object]:
    """The code and repair rule of a tool call the tool refused, carried in its result."""
    return result.get("code"), result.get("details", {}).get("rule")


OPAQUE = b"\xff\xfe\x00LIMIT"
"""Bytes no text tool reads, which ``code.run`` still reads from the mount."""

OPAQUE_HEX = "from pathlib import Path\nPath('/inputs/data/blob.bin').read_bytes().hex()"
"""``code.run`` source returning the mounted opaque file's bytes as hex."""


def test_agent_file_tools_read_without_extraction(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path: Path
) -> None:
    raw = '{\n  "limit": 100,\n  "tiers": ["standard"]\n}\n'
    body = "".join(f"line {number}\n" for number in range(1, 2001))
    source = tree(
        tmp_path / "source",
        {"policy.json": raw, "long.txt": body, "policy.pdf": CORRUPT_PDF, "blob.bin": OPAQUE},
    )
    cards.upload_artifact(source, pinned_upload("raw-records"))
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "raw-desk")

    results, record = probe.play(
        ("fs.read", {"path": "/inputs/data/policy.json"}),
        ("fs.read", {"path": "/inputs/data/long.txt"}),
        ("fs.read", {"path": "/inputs/data"}),
        ("fs.read", {"path": "/inputs/data/blob.bin"}),
        ("fs.read", {"path": "/inputs/data/policy.pdf"}),
        ("fs.search", {"query": "LIMIT"}),
        ("code.run", {"source": OPAQUE_HEX}),
    )
    [policy, first_page, directory, blob, pdf, found, ran] = results

    assert lines(policy) == list(enumerate(raw.splitlines(), start=1))
    assert policy["next"] is None, policy
    page = lines(first_page)
    assert page[0] == (1, "line 1") and 0 < len(page) < 2000, len(page)
    [resumed] = probe.play(
        ("fs.read", {"path": "/inputs/data/long.txt", "start": first_page["next"]})
    )[0]
    assert lines(resumed)[0] == (len(page) + 1, f"line {len(page) + 1}")
    assert [tool_refusal(directory), tool_refusal(blob)] == [
        (VALIDATION, "regular_file"),
        (VALIDATION, "utf8_text"),
    ]
    assert "fs.list" in directory["error"] and "fs.extract" in blob["error"], (directory, blob)
    assert recorded_codes(record) == [VALIDATION, VALIDATION], "the record keeps the model's code"
    assert lines(pdf) == [(1, "%PDF-1.7"), (2, "not a document")], "reading never extracts"
    assert hits(found) == [("/inputs/data/policy.json", 2)], "binary bytes are never searched"
    assert ran["value"] == repr(OPAQUE.hex()), "code.run reads the opaque mounted bytes"
    assert tools_called(record)[-1] == "code.run"


def test_agent_file_search_supports_regex_across_files(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path: Path
) -> None:
    source = tree(
        tmp_path / "source",
        {
            "src/refunds.py": "def refund():\n    return REFUND_LIMIT\nrefund refund\n",
            "src/deep/rules.txt": "Refund(x) applies\n",
            "src-old/stale.txt": "refund outside the selection\n",
            ".hidden/notes.txt": "refund hidden\n",
            "blob.bin": b"\xff\xfe refund",
            "many.txt": "match\n" * 4000,
        },
    )
    cards.upload_artifact(source, pinned_upload("code-tree"))
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "search-desk")

    results, record = probe.play(
        ("fs.search", {"query": "refund"}),
        ("fs.search", {"query": "refund", "case_sensitive": True}),
        ("fs.search", {"query": "Refund(x)"}),
        ("fs.search", {"query": r"^def \w+\(", "regex": True}),
        ("fs.search", {"query": "refund", "path": "/inputs/src/deep"}),
        ("fs.search", {"query": "refund", "path": "/inputs/src/refunds.py"}),
        ("fs.search", {"query": "refund", "glob": "*.py"}),
        ("fs.search", {"query": "refund", "glob": "inputs/src/**/*.txt"}),
        ("fs.search", {"query": "(", "regex": True}),
        ("fs.search", {"query": "refund", "glob": "["}),
        ("fs.search", {"query": "refund", "path": "/inputs/missing"}),
        ("fs.search", {"query": "no such text"}),
        ("fs.search", {"query": "match"}),
        ("fs.extract", {"path": "/inputs/src/deep/rules.txt", "output_path": "/work/rules.json"}),
        ("fs.search", {"query": "Refund(x)", "path": "/work"}),
        ("fs.read", {"path": "/inputs/src/refunds.py"}),
    )
    [
        insensitive,
        sensitive,
        literal,
        regex,
        subtree,
        single,
        basename,
        recursive,
        bad_regex,
        bad_glob,
        bad_scope,
        none,
        many,
        _,
        scratch,
        context,
    ] = results

    py, txt, hidden = (
        "/inputs/src/refunds.py",
        "/inputs/src/deep/rules.txt",
        "/inputs/.hidden/notes.txt",
    )
    assert hits(insensitive) == [(hidden, 1), (txt, 1), (py, 1), (py, 2), (py, 3)]
    assert hits(sensitive) == [(hidden, 1), (py, 1), (py, 3)]
    assert hits(literal) == [(txt, 1)]
    assert hits(regex) == [(py, 1)]
    assert hits(subtree) == [(txt, 1)]
    assert hits(single) == [(py, 1), (py, 2), (py, 3)]
    assert hits(basename) == [(py, 1), (py, 2), (py, 3)]
    assert hits(recursive) == [(txt, 1)]
    assert [tool_refusal(each) for each in (bad_regex, bad_glob, bad_scope)] == [
        (VALIDATION, "search_pattern"),
        (VALIDATION, "search_glob"),
        (VALIDATION, "workspace_missing"),
    ]
    assert recorded_codes(record) == [VALIDATION] * 3, "the record keeps the model's code"
    assert none == {"matches": [], "truncated": False}
    assert many["truncated"] is True and 0 < len(many["matches"]) < 4000, len(many["matches"])
    [(path, _)] = hits(scratch)
    assert path == "/work/rules.json" and scratch["matches"][0]["sources"] == []
    assert lines(context)[1] == (2, "    return REFUND_LIMIT")
    assert tools_called(record)[-3:] == ["fs.extract", "fs.search", "fs.read"]

    wyrd_server.flush_bifrost()
    query: dict[str, object] = {
        "sql": "SELECT count(*) AS judged FROM bifrost.verification.results "
        "WHERE service_name = 'search-desk'",
        "max_rows": 1,
    }
    [found, read, queried], record = probe.play(
        ("fs.search", {"query": "REFUND_LIMIT"}),
        ("fs.read", {"path": "/inputs/src/refunds.py", "start": 1}),
        ("bifrost.query", query),
    )
    assert hits(found) == [(py, 2)]
    assert lines(read)[0] == (2, "    return REFUND_LIMIT"), "the read starts at the hit"
    assert (queried["columns"][0]["name"], queried["rows"]) == ("judged", [[1]]), (
        "the earlier probe is retained and queryable"
    )
    assert tools_called(record) == ["fs.search", "fs.read", "bifrost.query"]


def test_agent_extract_tool_writes_explicit_output(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path: Path
) -> None:
    source = tree(
        tmp_path / "source",
        {"handbook.md": "# Handbook\nEscalate.\n", "policy.pdf": CORRUPT_PDF, "blob.bin": b"\x00"},
    )
    cards.upload_artifact(source, pinned_upload("extractable-docs"))
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "extract-desk")

    results, record = probe.play(
        ("fs.extract", {"path": "/inputs/docs/handbook.md", "output_path": "/work/handbook.json"}),
        ("fs.read", {"path": "/work/handbook.json"}),
        ("fs.extract", {"path": "/inputs/docs/handbook.md", "output_path": "/work/handbook.json"}),
        ("fs.extract", {"path": "/inputs/docs/policy.pdf", "output_path": "/work/policy.json"}),
        ("fs.extract", {"path": "/inputs/docs/blob.bin", "output_path": "/work/blob.json"}),
        ("fs.extract", {"path": "/inputs/docs", "output_path": "/work/docs.json"}),
        ("fs.extract", {"path": "/inputs/docs/handbook.md", "output_path": "/inputs/x.json"}),
        ("fs.extract", {"path": "/inputs/docs/handbook.md", "output_path": "/work/../x.json"}),
        ("fs.list", {"path": "/work"}),
    )
    [extracted, read, *refused, listed] = results

    assert extracted["output_path"] == "/work/handbook.json"
    assert len(extracted["sources"]) == 1 and extracted["extractor_version"], extracted
    text = "\n".join(text for _, text in lines(read))
    assert json.loads(text) == {"format": "markdown", "text": "# Handbook\nEscalate.\n"}
    assert all(not unit.get("sources") for unit in read["units"]), "scratch is no citation source"
    assert [tool_refusal(each) for each in refused] == [
        (VALIDATION, "output_exists"),
        (VALIDATION, "extraction_refused"),
        (VALIDATION, "extractable_document"),
        (VALIDATION, "regular_file"),
        (VALIDATION, "output_path"),
        (VALIDATION, "output_path"),
    ]
    assert recorded_codes(record) == [VALIDATION] * 6, "the record keeps the model's code"
    assert [each["path"] for each in listed["files"]] == ["/work/handbook.json"]


EVIDENCE_DOCS: dict[str, str | bytes] = {
    "policy.md": "# Returns\nReturns are accepted within 30 days of delivery.\nSale items are final.\n",
    "terms.json": '{"window_days": 30, "notes": ["no refunds on sale items"]}',
}
"""A return policy and its terms, the original evidence an evidence judge searches."""


@pytest.fixture(scope="module")
def evidence_desk(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path_factory: pytest.TempPathFactory
) -> Probe:
    """The ``evidence-desk`` Service over ``EVIDENCE_DOCS``, uploaded once as ``evidence-docs`` 1.0.0."""
    home = tmp_path_factory.mktemp("evidence-desk")
    cards.upload_artifact(tree(home / "source", EVIDENCE_DOCS), pinned_upload("evidence-docs"))
    return Probe(cards, wyrd_server, home / "probe", "evidence-desk")


def judged(
    probe: Probe, script: list[tuple[str, dict[str, object]]], judge: dict[str, object]
) -> tuple[list[Any], RequirementResult]:
    """Play ``script`` through the probe and ``judge`` through the evidence judge.

    Returns the probe's tool results and the judge's ``supported`` requirement.
    """
    calls = [{"tool": tool, "arguments": arguments} for tool, arguments in script]
    result = probe.state.run().observe.verify(probe.verifier, script=calls, judge=judge)
    played = step(result, "probe")
    assert played["status"] == "succeeded", played
    return cast("dict[str, Any]", played.get("output"))["results"], requirement(result, "supported")


def evidence(found: dict[str, Any]) -> list[tuple[str, str, dict[str, Any]]]:
    """Each evidence ``fs.search`` match or ``fs.read`` unit as its path, text and original source."""
    items = found.get("matches", found.get("units", []))
    return [(each.get("path", found.get("path")), each["text"], each["source"]) for each in items]


def test_a_judge_cites_the_evidence_its_tools_returned(
    evidence_desk: Probe, receiver: Receiver
) -> None:
    probe = evidence_desk
    script: list[tuple[str, dict[str, object]]] = [
        ("fs.list", {"path": "/inputs/docs"}),
        ("fs.search", {"query": "reimburse", "view": "evidence"}),
        ("fs.search", {"query": "return|refund", "regex": True, "view": "evidence"}),
        ("fs.read", {"path": "/inputs/docs/terms.json", "view": "evidence"}),
        ("fs.read", {"path": "/inputs/docs/policy.md"}),
    ]
    asked = len(receiver.to("/v1/chat/completions"))

    # The judge searches without a match, refines its terms, and cites the second passage it found.
    calls = [{"tool": tool, "arguments": arguments} for tool, arguments in script]
    results, supported = judged(probe, script, {"calls": calls, "cite": [{"result": 2, "item": 1}]})
    [listed, missed, found, terms, raw] = results

    assert {each["path"]: each["evidence"] for each in listed["files"]} == {
        "/inputs/docs/policy.md": True,
        "/inputs/docs/terms.json": True,
    }
    [policy, terms_slot] = [each["sources"][0] for each in listed["files"]]
    assert missed == {"matches": [], "truncated": False, "unavailable": 0}

    def line(slot: str, number: int) -> dict[str, Any]:
        return {"slot": slot, "locator": {"lines": {"start": number, "end": number}}}

    def pointer(slot: str, at: str) -> dict[str, Any]:
        return {"slot": slot, "locator": {"json_pointer": at}}

    # Text files are cited by their lines and JSON files by the pointer of each value, as
    # citation validation reads them.
    assert evidence(found) == [
        ("/inputs/docs/policy.md", "# Returns", line(policy, 1)),
        (
            "/inputs/docs/policy.md",
            "Returns are accepted within 30 days of delivery.",
            line(policy, 2),
        ),
        ("/inputs/docs/terms.json", "no refunds on sale items", pointer(terms_slot, "/notes/0")),
    ]
    assert found["truncated"] is False
    assert evidence(terms) == [
        ("/inputs/docs/terms.json", "30", pointer(terms_slot, "/window_days")),
        ("/inputs/docs/terms.json", "no refunds on sale items", pointer(terms_slot, "/notes/0")),
    ]
    assert terms["next"] is None
    references = [each["reference"] for each in [*found["matches"], *terms["units"]]]
    assert len(set(references)) == len(references), "every returned passage has its own reference"
    assert "reference" not in json.dumps(raw), "the file view keeps its raw lines"
    assert lines(raw)[1] == (2, "Returns are accepted within 30 days of delivery.")

    # The recorded citation is the original line Wyrd issued, not a coordinate the model wrote.
    assert supported["outcome"] == "passed", supported
    assert supported["citations"] == [line(policy, 2)]
    assert "rejected_citations" not in supported
    # The judge chooses a reference for what its tools returned, or cites a
    # source bound into its own prompt directly; it never writes a workspace locator.
    schema = next(
        each.body["response_format"]["json_schema"]["schema"]
        for each in receiver.to("/v1/chat/completions")[asked:]
        if "FS JUDGE" in json.dumps(each.body)
    )
    by_reference, direct = schema["$defs"]["Citation"]["anyOf"]
    assert by_reference == {
        "type": "object",
        "properties": {"reference": {"type": "string"}, "quote": {"type": ["string", "null"]}},
        "required": ["reference", "quote"],
        "additionalProperties": False,
    }, schema
    assert direct["required"] == ["slot", "locator", "quote"], schema


def test_a_judge_cites_only_references_its_own_attempt_returned(
    evidence_desk: Probe, receiver: Receiver
) -> None:
    probe = evidence_desk
    search: list[tuple[str, dict[str, object]]] = [
        ("fs.search", {"query": "30 days", "view": "evidence"})
    ]
    calls = [{"tool": tool, "arguments": arguments} for tool, arguments in search]

    def cites(*cite: dict[str, object]) -> RequirementResult:
        return judged(probe, search, {"calls": calls, "cite": list(cite)})[1]

    asked = len(receiver.to("/v1/chat/completions"))
    first = cites({"result": 0, "item": 0})
    [returned] = [
        json.loads(each["content"])
        for each in receiver.to("/v1/chat/completions")[asked:][-1].body["messages"]
        if each.get("role") == "tool"
    ]
    earlier = returned["matches"][0]["reference"]
    assert first["outcome"] == "passed", first
    [cited] = first["citations"]

    # Optional citations do not soften a reference this attempt's tools never returned.
    refused = {
        "invented": cites({"reference": "ref-0000000000000000-1"}),
        "expired": cites({"reference": earlier}),
        "beside a valid one": cites({"result": 0, "item": 0}, {"reference": earlier}),
    }
    for case, result in refused.items():
        assert result["outcome"] == "inconclusive", (case, result)
        assert "did not return" in result["reason"], (case, result)
        assert "ref-" not in result["reason"], "the reason never echoes model output"
        assert result.get("citations", []) == [], (case, result)
        assert "rejected_citations" not in result, (case, result)
    # The same passage, issued again in a later attempt, is cited canonically there.
    assert cites({"result": 0, "item": 0})["citations"] == [cited]


THREE_PAGES = FIXTURES / "cards/verifier_building_blocks/samples/three-pages.pdf"
"""A three-page PDF whose page 3 says refunds are issued within 14 days."""

REWRITE = "from pathlib import Path\nPath('/work/policy.json').write_text('{}')"
"""``code.run`` source replacing the extraction output."""


def test_an_extracted_page_is_cited_as_the_original_page(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "page-desk")
    asked = len(receiver.to("/v1/chat/completions"))
    page_search = {"query": "14 days", "view": "evidence"}
    script: list[tuple[str, dict[str, object]]] = [
        ("fs.extract", {"path": "/inputs/policy.pdf", "output_path": "/work/policy.json"}),
        ("fs.read", {"path": "/work/policy.json"}),
        ("fs.search", {**page_search, "path": "/work/policy.json"}),
        ("code.run", {"source": REWRITE}),
        ("fs.read", {"path": "/work/policy.json", "view": "evidence"}),
        ("fs.read", {"path": "/work/policy.json"}),
        ("fs.extract", {"path": "/inputs/policy.pdf", "output_path": "/work/again.json"}),
        ("fs.write", {"path": "/work/notes.txt", "content": "Refunds are issued within 14 days\n"}),
        ("fs.search", {**page_search, "path": "/work"}),
    ]
    calls = [{"tool": tool, "arguments": arguments} for tool, arguments in script]

    # The judge cites the page-3 passage it found before the extraction was rewritten.
    result = probe.state.run().observe.verify(
        probe.verifier,
        judge={"calls": calls, "cite": [{"result": 2, "item": 0}]},
        policy=verify.File(THREE_PAGES, format="pdf"),
    )
    supported = requirement(result, "supported")
    final = receiver.to("/v1/chat/completions")[asked:][-1].body["messages"]
    [extracted, raw, found, _, stale, edited, again, _, both] = [
        each["content"] for each in final if each.get("role") == "tool"
    ]

    # The extraction keeps its locked shape; the page-3 passage is cited as page 3 of the PDF.
    assert json.loads(extracted)["evidence"] is True
    assert '"pages"' in "".join(text for _, text in lines(json.loads(raw)))
    [hit] = json.loads(found)["matches"]
    pdf = hit["source"]["slot"]
    assert hit["source"] == {"slot": pdf, "locator": {"page": 3}}
    # Once code.run rewrites the output its mapping is gone, yet the file still reads.
    assert "evidence_view" in stale, stale
    assert lines(json.loads(edited)) == [(1, "{}")]
    # A fresh extraction restores provenance; scratch with the same words has none.
    assert json.loads(again)["evidence"] is True
    assert [(each["path"], each["source"]) for each in json.loads(both)["matches"]] == [
        ("/work/again.json", {"slot": pdf, "locator": {"page": 3}})
    ]
    assert json.loads(both)["unavailable"] == 2, "the rewritten output and the scratch note"

    # The reference issued before the rewrite still names the pinned original page.
    assert supported["outcome"] == "passed", supported
    assert supported["citations"] == [{"slot": pdf, "locator": {"page": 3}}]
    assert "rejected_citations" not in supported


RAW_SEARCH = {"query": "escalate", "path": "/inputs/policy.pdf", "view": "evidence"}
"""The raw-PDF judge's first tool call: an evidence-view search of the mounted original."""

RAW_READ = {"path": "/inputs/policy.pdf", "view": "evidence"}
"""The raw-PDF judge's second tool call: the mounted original's evidence pages."""

NESTED_EVIDENCE = (
    "import json\n"
    f"found = await call_tool('fs.search', {RAW_SEARCH!r})\n"
    f"read = await call_tool('fs.read', {RAW_READ!r})\n"
    "pages = [hit['source'] for hit in found['matches']]\n"
    "print(json.dumps({'matches': [unit for unit in read['units']"
    " if unit['source'] in pages]}))"
)
"""``code.run`` source making the raw-PDF judge's search and read itself and printing the hit page."""


MARKED_POLICY = FIXTURES / "cards/artifact_workspaces/marked-policy.pdf"
"""A two-page PDF whose second page alone says outages escalate with code ``MARKER-0000000000000000``."""


def marked_policy(marker: str) -> bytes:
    """``MARKED_POLICY`` naming ``marker``, of the placeholder's length, instead."""
    return MARKED_POLICY.read_bytes().replace(b"MARKER-0000000000000000", marker.encode())


def raw_judge(*script: tuple[str, Mapping[str, object]], **cite: object) -> dict[str, object]:
    """The raw-PDF judge's ``judge`` input: play ``script``, then cite ``cite`` when given."""
    calls = [{"tool": tool, "arguments": arguments} for tool, arguments in script]
    return {"calls": calls, "cite": [cite] if cite else []}


def judge_requests(receiver: Receiver, asked: int) -> list[dict[str, Any]]:
    """Every raw-PDF judge request since ``asked``, in arrival order."""
    return [
        each.body
        for each in receiver.to("/v1/chat/completions")[asked:]
        if "FS JUDGE" in json.dumps(each.body)
    ]


def judge_returned(requests: list[dict[str, Any]]) -> list[Any]:
    """What each tool call returned to the judge, from its last request."""
    return [
        json.loads(each["content"])
        for each in requests[-1]["messages"]
        if each.get("role") == "tool"
    ]


@pytest.fixture(scope="module")
def raw_pdf_desk(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path_factory: pytest.TempPathFactory
) -> Probe:
    """The ``raw-pdf-desk`` Service, run as a key granted every tool."""
    return Probe(cards, wyrd_server, tmp_path_factory.mktemp("raw-pdf-desk"), "raw-pdf-desk")


def test_transaction_policy_binds_the_submitted_slot(
    cards: Cards, tmp_path: Path, receiver: Receiver
) -> None:
    source = "transaction.amount <= transaction.limit"
    check = {"kind": "policy", "language": "cel", "on": "inputs.transaction", "source": source}
    schema = {
        "type": "object",
        "properties": {"amount": {"type": "integer"}, "limit": {"type": "integer"}},
        "required": ["amount", "limit"],
    }
    verifier = {
        "apiVersion": "wyrd/v1",
        "kind": "Verifier",
        "metadata": {"name": "payment-cap", "version": "1.0.0"},
        "spec": {
            "inputs": {"transaction": {"type": "json", "schema": schema}},
            "requirements": [{"id": "cap", "statement": "Within limit", "check": check}],
        },
    }
    service = {
        "apiVersion": "wyrd/v1",
        "kind": "Service",
        "metadata": {"name": "payment-desk", "version": "1.0.0"},
        "spec": {"verified_by": [{"verifier": "./cap.yaml"}]},
    }
    (tmp_path / "cap.yaml").write_text(json.dumps(verifier))
    path = tmp_path / "service.yaml"
    path.write_text(json.dumps(service))
    receipt = cards.declare_from_path(path)
    [ref] = [row.card_ref for row in receipt.outcomes if row.card_ref.name == "payment-cap"]
    assert cards.get(ref).spec["requirements"][0]["check"] == check
    state = WyrdState.from_path(pull(cards, "payment-desk", tmp_path / "bundle"), WyrdClient())
    before = len(receiver.to("/v1/chat/completions"))
    for amount, expected in [(125, "passed"), (126, "failed")]:
        result = state.run().observe.verify(
            "payment-cap", transaction={"amount": amount, "limit": 125}
        )
        assert result.verdict == expected
        assert requirement(result, "cap")["outcome"] == expected
    assert len(receiver.to("/v1/chat/completions")) == before


@pytest.fixture(scope="module")
def passage_desk(
    cards: Cards, wyrd_server: WyrdTestServer, tmp_path_factory: pytest.TempPathFactory
) -> Probe:
    """Both passage policies share the same registered judge and three-turn limit."""
    return Probe(cards, wyrd_server, tmp_path_factory.mktemp("passage-desk"), "passage-desk")


def passage_run(
    probe: Probe,
    receiver: Receiver,
    queued: bool,
    marker: str | None,
    script: dict[str, object],
    *,
    strict: bool = False,
    outcome: str = "inconclusive",
    fields: Mapping[str, object] | None = None,
) -> tuple[RequirementResult, list[dict[str, Any]]]:
    """Compare each returned judgment with the independently fetched execution record."""
    name = "passage-strict" if strict else probe.verifier
    judge = {**script, "outcome": outcome, "fields": fields or {"data": {"detail": "abstention"}}}
    inputs: dict[str, Any] = {"judge": judge}
    if marker is not None:
        inputs["policy"] = verify.File(marked_policy(marker), format="pdf")
    before = len(receiver.to("/v1/chat/completions"))
    observe = probe.state.run().observe
    if queued:
        execution = observe.submit(name, **inputs)
        assert isinstance(execution, verify.Execution)
        result = execution.wait(WAIT_SECONDS)
    else:
        result = observe.verify(name, **inputs)
    judged = requirement(result, "supported")
    assert result.verdict == judged["outcome"]
    [saved] = details(result.execution_id)["outcome"]["requirements"]
    for key in ("id", "outcome", "detail", "reason", "data", "citations", "rejected_citations"):
        assert saved.get(key) == judged.get(key), (key, saved, judged)
    return judged, judge_requests(receiver, before)


def accepted_passage(
    judged: RequirementResult, outcome: str, quote: str | None, *, strict: bool = False
) -> None:
    """Only the opted-in authored inconclusive carries a server marker."""
    assert judged["outcome"] == outcome
    assert judged["reason"] == "the cited evidence supports the claim"
    assert judged["data"] == {"detail": "abstention"}
    assert judged.get("detail") == (
        "abstention" if not strict and outcome == "inconclusive" else None
    )
    assert "rejected_citations" not in judged
    expected = [] if quote is None else [{"slot": "policy", "locator": {"page": 2}, "quote": quote}]
    assert judged.get("citations", []) == expected


def refused_passage(judged: RequirementResult, reason: str) -> None:
    """A failed check exposes its own diagnostic and no accepted judgment."""
    assert judged["outcome"] == "inconclusive"
    assert reason in judged["reason"], judged
    assert "data" not in judged and "detail" not in judged
    assert not judged.get("citations")


@pytest.mark.parametrize("queued", [False, True])
def test_passage_judge_returns_displayed_text_and_distinguishes_abstention(
    cards: Cards, passage_desk: Probe, receiver: Receiver, queued: bool
) -> None:
    marker = f"MARKER-{secrets.token_hex(8)}"
    sentence = f"Outages escalate with code {marker}."
    prompt = CardRef(**cards.get(CardRef("Agent", "passage-judge", "1.0.0")).spec["prompt"])
    stored = cards.get(prompt).spec
    search = raw_judge(("fs.search", RAW_SEARCH), result=0, item=0)
    judged, requests = passage_run(passage_desk, receiver, queued, marker, search, outcome="passed")
    assert len(requests) == 2
    assert marker not in json.dumps(requests[0])
    [found] = judge_returned(requests)
    [hit] = found["matches"]
    assert hit["text"] == sentence
    accepted_passage(judged, "passed", sentence)
    schema = requests[0]["response_format"]["json_schema"]["schema"]
    guidance = schema["properties"]["citations"]["description"].lower()
    assert "null" in guidance and "quote" in guidance and "passage" in guidance

    nested = raw_judge(("code.run", {"source": NESTED_EVIDENCE}), result=0, item=0)
    judged, requests = passage_run(passage_desk, receiver, queued, marker, nested, outcome="passed")
    assert len(requests) == 2
    [coded] = judge_returned(requests)
    [unit] = json.loads(coded["output"])["matches"]
    assert unit["text"] == sentence
    accepted_passage(judged, "passed", sentence)
    assert cards.get(prompt).spec == stored

    for strict in (False, True):
        read = raw_judge(("fs.read", RAW_READ), result=0, item=1)
        judged, requests = passage_run(passage_desk, receiver, queued, marker, read, strict=strict)
        assert len(requests) == 2
        [pages] = judge_returned(requests)
        assert pages["units"][1]["text"] == sentence
        accepted_passage(judged, "inconclusive", sentence, strict=strict)
        for outcome in ("inconclusive", "passed", "failed"):
            judged, requests = passage_run(
                passage_desk, receiver, queued, marker, raw_judge(), strict=strict, outcome=outcome
            )
            if not strict and outcome == "inconclusive":
                assert len(requests) == 1
                accepted_passage(judged, outcome, None)
            else:
                assert len(requests) == 3
                refused_passage(judged, "no accepted citation")
                assert "rejected_citations" not in judged


@pytest.mark.parametrize("queued", [False, True])
def test_passage_correction_uses_only_current_references(
    passage_desk: Probe, receiver: Receiver, queued: bool
) -> None:
    marker = f"MARKER-{secrets.token_hex(8)}"
    local = {"result": 0, "item": 0}
    altered = "OUTAGES escalate with code"
    script = raw_judge(("fs.search", RAW_SEARCH))
    script["cite"] = [local, {**local, "quote": altered}]
    repaired = {**script, "repair": [{**local, "quote": "Outages escalate"}]}
    judged, requests = passage_run(passage_desk, receiver, queued, marker, repaired)
    accepted_passage(judged, "inconclusive", "Outages escalate")
    [found] = judge_returned(requests)
    earlier = found["matches"][0]["reference"]

    corrections = [requests]
    for stale in (False, True):
        if stale:
            script["cite"] = [local, {"reference": earlier}]
        judged, refused = passage_run(passage_desk, receiver, queued, marker, script)
        if stale:
            refused_passage(judged, "did not return")
            assert "rejected_citations" not in judged
            assert earlier not in judged["reason"]
        else:
            refused_passage(judged, "invalid citation")
            [rejection] = judged["rejected_citations"]
            assert rejection["citation"] == {
                "slot": "policy",
                "locator": {"page": 2},
                "quote": altered,
            }
            assert rejection["reason"]
        corrections.append(refused)
    for turns in corrections:
        assert len(turns) == 3
        [found] = judge_returned(turns)
        correction = turns[-1]["messages"][-1]
        assert correction["role"] == "user"
        text = correction["content"]
        assert "citations[1]:" in text and "citations[0]" not in text
        for secret in (marker, altered, earlier, found["matches"][0]["reference"]):
            assert secret not in text


@pytest.mark.parametrize("queued", [False, True])
def test_passage_errors_cannot_author_an_abstention(
    receiver: Receiver, tmp_path: Path, queued: bool
) -> None:
    # The upstream failure puts this deployment into cooldown.
    with WyrdTestServer(verification_runtime=True, provider_base_url=receiver.url) as server:
        probe = Probe(Cards(), server, tmp_path, "passage-desk")
        marker = f"MARKER-{secrets.token_hex(8)}"
        for strict in (False, True):
            for policy, fields, reason, turns in (
                (None, None, "was not supplied", 0),
                (marker, {"data": {"detail": 42}}, "WYRD_AGENT_422_STRUCTURED_INVALID", 3),
                (
                    marker,
                    {"data": {"detail": "ok"}, "detail": "abstention"},
                    "WYRD_AGENT_422_STRUCTURED_INVALID",
                    3,
                ),
            ):
                judged, requests = passage_run(
                    probe, receiver, queued, policy, raw_judge(), fields=fields, strict=strict
                )
                assert len(requests) == turns
                refused_passage(judged, reason)
                assert "rejected_citations" not in judged
        outage = {**raw_judge(), "status": "PROVIDER-DOWN"}
        judged, requests = passage_run(probe, receiver, queued, marker, outage)
        assert requests
        refused_passage(judged, "SKALD_PROVIDERS_5XX_UPSTREAM")
        assert "rejected_citations" not in judged


def test_combined_policy_preserves_each_decision(
    cards: Cards, tmp_path: Path, receiver: Receiver
) -> None:
    configure_gateway(WyrdClient())
    fixtures = FIXTURES / "cards/artifact_workspaces"
    shutil.copyfile(fixtures / "raw-pdf-judge.yaml", tmp_path / "raw-pdf-judge.yaml")
    (tmp_path / "combined.yaml").write_text(
        """apiVersion: wyrd/v1
kind: Verifier
metadata: {name: combined-check, version: 1.0.0}
spec:
  inputs:
    transaction:
      type: json
      schema:
        type: object
        properties: {amount: {type: integer}, limit: {type: integer}}
        required: [amount, limit]
    judge: {type: json, schema: {type: object}}
    policy: {type: media, formats: [pdf], max_bytes: 65536}
  requirements:
    - id: cap
      statement: Within the trusted limit
      check: {kind: policy, language: cel, on: inputs.transaction, source: "transaction.amount <= transaction.limit"}
    - id: rule
      statement: The escalation code is documented
      check:
        kind: agent
        agent: ./raw-pdf-judge.yaml
        inputs: {judge: inputs.judge}
        workspace: {/inputs/policy.pdf: inputs.policy}
        citations_required: true
        citation_precision: passage
        allow_uncited_inconclusive: true
"""
    )
    service = tmp_path / "service.yaml"
    service.write_text(
        "apiVersion: wyrd/v1\nkind: Service\nmetadata: {name: combined-desk, version: 1.0.0}\n"
        "spec:\n  verified_by:\n    - verifier: ./combined.yaml\n"
    )
    cards.declare_from_path(service)
    state = WyrdState.from_path(pull(cards, "combined-desk", tmp_path / "bundle"), WyrdClient())
    marker = f"MARKER-{secrets.token_hex(8)}"
    policy = verify.File(marked_policy(marker), format="pdf")
    for queued in (False, True):
        for amount, cap, rule, expected in (
            (125, "passed", "passed", "passed"),
            (126, "failed", "passed", "failed"),
            (125, "passed", "inconclusive", "inconclusive"),
        ):
            observe = state.run().observe
            judge = (
                raw_judge(("fs.search", RAW_SEARCH), result=0, item=0)
                if rule == "passed"
                else {**raw_judge(), "outcome": "inconclusive"}
            )
            before = len(receiver.to("/v1/chat/completions"))
            transaction = {"amount": amount, "limit": 125}
            if queued:
                execution = observe.submit(
                    "combined-check", transaction=transaction, judge=judge, policy=policy
                )
                assert isinstance(execution, verify.Execution)
                result = execution.wait(WAIT_SECONDS)
            else:
                result = observe.verify(
                    "combined-check", transaction=transaction, judge=judge, policy=policy
                )
            assert result.verdict == expected
            assert requirement(result, "cap")["outcome"] == cap
            judged = requirement(result, "rule")
            assert judged["outcome"] == rule
            requests = judge_requests(receiver, before)
            assert marker not in json.dumps(requests[0])
            if rule == "passed":
                [found] = judge_returned(requests)
                [hit] = found["matches"]
                assert marker in hit["text"]
                [citation] = judged["citations"]
                assert citation == {"slot": "policy", "locator": {"page": 2}, "quote": hit["text"]}
            else:
                assert judged.get("detail") == "abstention"
            rows = details(result.execution_id)["outcome"]["requirements"]
            assert {row["id"]: row["outcome"] for row in rows} == {"cap": cap, "rule": rule}
            [saved] = [row for row in rows if row["id"] == "rule"]
            assert saved.get("citations", []) == judged.get("citations", [])
            assert saved.get("detail") == judged.get("detail")


def test_a_raw_pdf_is_searched_read_and_cited_without_extraction(
    cards: Cards, raw_pdf_desk: Probe, receiver: Receiver, tmp_path: Path
) -> None:
    marker = f"MARKER-{secrets.token_hex(8)}"
    pdf = marked_policy(marker)
    source = tree(tmp_path / "source", {"policy.pdf": pdf})
    uploaded = cards.upload_artifact(source, pinned_upload("raw-policy"))
    assert inventory(cards, uploaded) == {"policy.pdf": len(pdf)}, "only the original is uploaded"
    probe = raw_pdf_desk
    judge = raw_judge(
        ("fs.search", RAW_SEARCH), ("fs.read", RAW_READ), result=1, item=1, quote=True
    )
    cited = {
        "slot": "policy",
        "locator": {"page": 2},
        "quote": f"Outages escalate with code {marker}.",
    }

    # An uploaded Artifact, the same Artifact again, and a direct File all reach the raw path.
    for policy in (
        verify.ArtifactRef(uploaded),
        verify.ArtifactRef(uploaded),
        verify.File(source / "policy.pdf", format="pdf"),
    ):
        asked = len(receiver.to("/v1/chat/completions"))
        result = probe.state.run().observe.verify(probe.verifier, judge=judge, policy=policy)

        supported = requirement(result, "supported")
        assert (result.verdict, supported["citations"]) == ("passed", [cited]), supported
        assert "rejected_citations" not in supported, supported
        [checked] = details(result.execution_id)["outcome"]["requirements"]
        assert [call["tool"] for call in checked.get("tool_calls", [])] == ["fs.search", "fs.read"]
        requests = judge_requests(receiver, asked)
        [first, *_] = requests
        assert [tool["function"]["name"] for tool in first["tools"]] == CONTROLS
        assert marker not in json.dumps(first), "the marker reaches the model only through a tool"
        [found, read] = judge_returned(requests)
        assert [(hit["path"], hit["source"]) for hit in found["matches"]] == [
            ("/inputs/policy.pdf", {"slot": "policy", "locator": {"page": 2}})
        ], "the first search finds the raw page"
        assert marker in found["matches"][0]["text"], found
        assert [unit["source"]["locator"] for unit in read["units"]] == [
            {"page": 1},
            {"page": 2},
        ], read
        assert "fs.extract" not in json.dumps(requests), "no extraction tool is offered or called"
    assert inventory(cards, uploaded) == {"policy.pdf": len(pdf)}, "no sidecar is prepared"

    # An Agent that may run code makes the same evidence calls from its program.
    asked = len(receiver.to("/v1/chat/completions"))
    coded = probe.state.run().observe.verify(
        "raw-pdf-desk-code",
        judge=raw_judge(("code.run", {"source": NESTED_EVIDENCE}), result=0, item=0, quote=True),
        policy=verify.ArtifactRef(uploaded),
    )
    supported = requirement(coded, "supported")
    assert (coded.verdict, supported["citations"]) == ("passed", [cited]), supported
    [checked] = details(coded.execution_id)["outcome"]["requirements"]
    assert recipients(checked.get("tool_calls", [])) == [
        ("model", "code.run"),
        ("code", "fs.search"),
        ("code", "fs.read"),
    ]
    assert all("error" not in call for call in checked.get("tool_calls", [])), checked
    assert "fs.extract" not in json.dumps(judge_requests(receiver, asked))


def test_raw_pdf_refusals_never_leak_its_marker(
    raw_pdf_desk: Probe, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    marker = f"MARKER-{secrets.token_hex(8)}"
    path = tree(tmp_path / "source", {"policy.pdf": marked_policy(marker)}) / "policy.pdf"
    policy = verify.File(path, format="pdf")
    probe = raw_pdf_desk
    denied = WyrdState.from_path(
        probe.bundle,
        WyrdClient(
            credential=wyrd_server.scoped_api_key("raw_pdf_denied", grants({"tool": "fs.list"}))
        ),
    )
    missing = {"path": "/inputs/missing.pdf", "view": "evidence"}
    extract = {"path": "/inputs/policy.pdf", "output_path": "/work/policy.json"}
    # A denied tool, a missing source, an undeclared tool, and an invented reference.
    cases: list[tuple[WyrdState, dict[str, object], list[tuple[object, object]]]] = [
        (
            denied,
            raw_judge(("fs.search", RAW_SEARCH), ("fs.read", RAW_READ)),
            [(DENIED, None)] * 2,
        ),
        (
            probe.state,
            raw_judge(("fs.search", {**RAW_SEARCH, **missing}), ("fs.read", missing)),
            [(VALIDATION, "workspace_missing")] * 2,
        ),
        (
            probe.state,
            raw_judge(("fs.extract", extract)),
            [("WYRD_AGENT_404_TOOL_NOT_IN_AGENT", None)],
        ),
        (probe.state, raw_judge(reference="ref-0000000000000000-1"), []),
    ]
    for state, judge, refused in cases:
        asked = len(receiver.to("/v1/chat/completions"))
        result = state.run().observe.verify(probe.verifier, judge=judge, policy=policy)

        supported = requirement(result, "supported")
        assert (result.verdict, supported.get("citations", [])) == ("inconclusive", []), supported
        requests = judge_requests(receiver, asked)
        returned = judge_returned(requests)
        assert [tool_refusal(each) for each in returned] == refused, returned
        assert marker not in json.dumps(requests), "no refused path hands the marker to the model"
        assert marker not in json.dumps(supported), supported


def test_a_judge_cites_a_prior_run_output_it_opened(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    experiment = f"cited-review-{secrets.token_hex(4)}"
    outputs = tree(tmp_path / "outputs", {"tables/predictions.csv": PREDICTIONS})
    with start_run(experiment, run_name="candidate") as run:
        run.log_artifact(outputs, path="outputs")
    finished: RunQuery = {
        "experiment": experiment,
        "statuses": ["finished"],
    }
    visible_runs(finished, 1)
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "opened-desk")

    # The judge finds the Run, lists its output, and opens the predictions it never had bound.
    discover: list[dict[str, object]] = [
        {"tool": "experiments.search_runs", "arguments": {**finished, "limit": 1}},
        {
            "tool": "experiments.list_artifacts",
            "arguments": {"run_id": {"from_result": 0, "at": ["items", 0, "run_id"]}},
        },
        {
            "tool": "artifacts.open",
            "arguments": {
                "source": {
                    "artifact": {
                        "card": {"from_result": 1, "at": ["items", 0, "card_ref"]},
                        "path": "tables/predictions.csv",
                    }
                },
                "selection": {"text": {}},
            },
        },
    ]

    def judged(calls: list[dict[str, object]], *cite: dict[str, object]) -> RequirementResult:
        result = probe.state.run().observe.verify(
            probe.verifier, judge={"calls": calls, "cite": list(cite)}
        )
        return requirement(result, "supported")

    # Before using them, the judge finds the Run and Artifact tools among its
    # selection and reads the exact schemas of the two it calls first.
    browse: list[dict[str, object]] = [
        {"control": "wyrd_search_tools", "arguments": {"query": "runs artifacts", "limit": 20}},
        {"control": "wyrd_describe_tool", "arguments": {"tool": "experiments.search_runs"}},
        {"control": "wyrd_describe_tool", "arguments": {"tool": "artifacts.open"}},
    ]
    asked = len(receiver.to("/v1/chat/completions"))
    supported = judged([*browse, *discover], {"result": 2, "item": 1})
    requests = receiver.to("/v1/chat/completions")[asked:]
    assert all(
        [tool["function"]["name"] for tool in request.body["tools"]] == CONTROLS
        for request in requests
    ), "every turn offers only the three controls"
    found, runs, opening, *_, opened = [
        json.loads(each["content"])
        for each in requests[-1].body["messages"]
        if each.get("role") == "tool"
    ]
    selected = {
        "experiments.search_runs",
        "experiments.list_artifacts",
        "artifacts.download",
        "artifacts.open",
        "fs.write",
    }
    assert {each["tool"] for each in found["tools"]} <= selected, found
    assert {"experiments.search_runs", "artifacts.open"} <= {
        each["tool"] for each in found["tools"]
    }, found
    assert (runs["tool"], runs["source"], runs["effect"]) == (
        "experiments.search_runs",
        "wyrd",
        "read",
    ), runs
    assert "experiment" in runs["input_schema"]["properties"], runs
    assert opening["tool"] == "artifacts.open", opening
    assert {"source", "selection"} <= set(opening["input_schema"]["properties"]), opening

    # Each unit of the exact original carries its own reference.
    assert opened["original"]["path"] == "tables/predictions.csv"
    assert opened["sha256"] == hashlib.sha256(PREDICTIONS.encode()).hexdigest()
    units = opened["content"]["text"]["units"]
    references = [unit["reference"] for unit in units]
    assert len(set(references)) == len(units) > 1, units

    # The required citation is accepted as the original's line under the slot the open consumed.
    assert supported["outcome"] == "passed", supported
    line_two = {"lines": {"start": 2, "end": 2}}
    [cited] = supported["citations"]
    assert cited["locator"] == line_two and cited["slot"].startswith("consumed_"), cited
    assert "rejected_citations" not in supported

    # A reference from that earlier attempt, or one never issued, names nothing in a later one.
    refused = {
        "expired": judged(discover, {"reference": references[1]}),
        "invented": judged(discover, {"reference": "ref-0000000000000000-1"}),
    }
    for case, result in refused.items():
        assert result["outcome"] == "inconclusive", (case, result)
        assert "did not return" in result["reason"], (case, result)
        assert result.get("citations", []) == [], (case, result)

    # A run that opened nothing cannot cite the consumed slot directly.
    unopened = judged([], {"slot": cited["slot"], "locator": line_two})
    assert unopened["outcome"] == "inconclusive", unopened
    assert unopened.get("citations", []) == [], unopened

    # A downloaded copy is cited as its original; once the copy is overwritten,
    # the reference issued for it still names the retained original.
    copy = "/work/predictions.csv"
    card = {"from_result": 1, "at": ["items", 0, "card_ref"]}
    custody: list[dict[str, object]] = [
        *discover[:2],
        {
            "tool": "artifacts.download",
            "arguments": {"card": card, "path": "tables/predictions.csv", "destination": copy},
        },
        {
            "tool": "artifacts.open",
            "arguments": {"source": {"workspace": {"path": copy}}, "selection": {"text": {}}},
        },
        {
            "tool": "fs.write",
            "arguments": {"path": copy, "content": "id,label,score\n9,stay,0.5\n"},
        },
        {
            "tool": "artifacts.open",
            "arguments": {"source": {"workspace": {"path": copy}}, "selection": {"text": {}}},
        },
    ]
    asked = len(receiver.to("/v1/chat/completions"))
    kept = judged(custody, {"result": 3, "item": 1})
    [*_, before, _, after] = [
        json.loads(each["content"])
        for each in receiver.to("/v1/chat/completions")[asked:][-1].body["messages"]
        if each.get("role") == "tool"
    ]
    assert before["original"]["path"] == "tables/predictions.csv"
    assert before["limitations"] == [], before["limitations"]
    assert all(unit["reference"] for unit in before["content"]["text"]["units"])
    assert after["original"] is None, "the overwritten copy is no longer the original"
    assert all("reference" not in unit for unit in after["content"]["text"]["units"])
    [unretained] = after["limitations"]
    assert "no exact Artifact original" in unretained and "nothing retains it" in unretained
    assert kept["outcome"] == "passed", kept
    [kept_citation] = kept["citations"]
    assert kept_citation["locator"] == line_two and kept_citation["slot"].startswith("consumed_")


def test_saved_citations_resolve_to_their_exact_originals(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    text = "Holdout AUC is reported for the candidate\nThe plot and table carry it\n"
    notes = cards.upload_artifact(
        tree(tmp_path / "notes", {"notes.txt": text}), pinned_upload("recorded-notes")
    )
    experiment = f"recorded-review-{secrets.token_hex(4)}"
    outputs = tree(
        tmp_path / "outputs",
        {"plots/roc.png": png(4, 2, PLOT_PIXELS), "tables/predictions.csv": PREDICTIONS},
    )
    with start_run(experiment, run_name="candidate") as run:
        run.log_artifact(outputs, path="outputs")
    finished: RunQuery = {
        "experiment": experiment,
        "statuses": ["finished"],
    }
    visible_runs(finished, 1)
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "recorded-desk")

    # The judge opens a crop of the discovered plot, a projection of its table,
    # and the mounted notes, then cites the crop, a row and a line.
    card = {"from_result": 1, "at": ["items", 0, "card_ref"]}
    calls: list[dict[str, object]] = [
        {"tool": "experiments.search_runs", "arguments": {**finished, "limit": 1}},
        {
            "tool": "experiments.list_artifacts",
            "arguments": {"run_id": {"from_result": 0, "at": ["items", 0, "run_id"]}},
        },
        {
            "tool": "artifacts.open",
            "arguments": {
                "source": {"artifact": {"card": card, "path": "plots/roc.png"}},
                "selection": {"image": {"crop": {"x": 1, "y": 0, "width": 2, "height": 2}}},
            },
        },
        {
            "tool": "artifacts.open",
            "arguments": {
                "source": {"artifact": {"card": card, "path": "tables/predictions.csv"}},
                "selection": {"table": {"columns": ["id", "score"]}},
            },
        },
        {
            "tool": "artifacts.open",
            "arguments": {
                "source": {"workspace": {"path": "/inputs/notes.txt"}},
                "selection": {"text": {}},
            },
        },
    ]
    judge = {
        "calls": calls,
        "cite": [{"result": 2, "item": 0}, {"result": 3, "item": 1}, {"result": 4, "item": 0}],
    }
    asked = len(receiver.to("/v1/chat/completions"))
    result = probe.state.run().observe.verify(probe.verifier, judge=judge)
    supported = requirement(result, "supported")
    [*_, listed, image, table, _] = [
        json.loads(each["content"])
        for each in receiver.to("/v1/chat/completions")[asked:][-1].body["messages"]
        if each.get("role") == "tool"
    ]

    # The plot's selected pixels and the table's ordered cells each carry a reference.
    assert image["content"]["image"]["reference"], image["content"]
    rows = table["content"]["table"]["rows"]
    assert [row["cells"] for row in rows] == [["1", "0.91"], ["2", "0.12"], ["3", "0.77"]]
    assert len({row["reference"] for row in rows}) == 3, rows

    # Each accepted citation names the location it consumed under a distinct slot.
    assert supported["outcome"] == "passed", supported
    assert "rejected_citations" not in supported
    plot_cited, row_cited, note_cited = supported["citations"]
    assert plot_cited["locator"] == {
        "region": {"page": 1, "x": 1.0, "y": 0.0, "width": 2.0, "height": 2.0}
    }
    assert row_cited["locator"] == {"lines": {"start": 3, "end": 3}}
    assert note_cited["locator"] == {"lines": {"start": 1, "end": 1}}
    slots = [each["slot"] for each in (plot_cited, row_cited, note_cited)]
    assert len(set(slots)) == 3, slots
    assert slots[0].startswith("consumed_") and slots[1].startswith("consumed_"), slots
    assert slots[2].startswith("attachment_"), slots

    # Once recorded, the saved result alone resolves every cited slot to its
    # exact file, and the declared input keeps its own meaning.
    saved = details(result.execution_id)["outcome"]
    [recorded] = [each for each in saved["requirements"] if each["id"] == "supported"]
    assert recorded["citations"] == supported["citations"]
    evidence = saved["evidence"]
    produced = listed["items"][0]["card_ref"]

    def resolved(slot: str) -> tuple[object, object]:
        original = cast("dict[str, object]", evidence[slot])
        assert original["kind"] == "artifact", original
        return original["artifact"], original["path"]

    assert resolved(slots[0]) == (produced, "plots/roc.png")
    assert resolved(slots[1]) == (produced, "tables/predictions.csv")
    notes_card = {"kind": "Artifact", "name": "recorded-notes", "version": "1.0.0"}
    assert resolved(slots[2]) == ({**notes_card, "uid": str(notes.uid)}, "notes.txt")
    assert evidence["judge"] == {"kind": "json", "value": judge}
    assert set(evidence) == {"judge", *slots}


def test_artifact_workspace_refusals_preserve_authority(
    cards: Cards,
    wyrd_server: WyrdTestServer,
    receiver: Receiver,
    other_tenant: str,
    tmp_path: Path,
) -> None:
    secret = f"SECRET-{secrets.token_hex(8)}"
    source = tree(tmp_path / "source", {"docs/guide.md": f"{secret}\n", "notes.txt": "n\n"})
    ref = cards.upload_artifact(source, pinned_upload("guarded-docs"))
    asked = len(receiver.to("/v1/chat/completions"))

    refused = {
        case: refusal(lambda case=case: declare(cards, f"cards/artifact_workspaces/{case}.yaml"))[0]
        for case in (
            "wrong-kind-check",
            "missing-card-check",
            "outside-inputs-check",
            "colliding-mounts-check",
            "unknown-field-check",
        )
    }
    assert refused == {
        "wrong-kind-check": "WYRD_LOADER_400_INVALID_ENVELOPE",
        "missing-card-check": "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY",
        "outside-inputs-check": "WYRD_LOADER_400_INVALID_ENVELOPE",
        "colliding-mounts-check": "WYRD_LOADER_400_INVALID_ENVELOPE",
        "unknown-field-check": "WYRD_LOADER_400_INVALID_ENVELOPE",
    }
    for case in refused:
        assert not cards.list(kind="Verifier", name=case).refs, case
    foreign = Cards(
        WyrdClient(
            credential=wyrd_server.bootstrap_service_in_tenant(
                other_tenant, ["admin"], name="artifact-foreigner"
            )
        )
    )
    assert {
        "declare": refusal(
            lambda: declare(foreign, "cards/artifact_workspaces/denied-desk-check.yaml")
        )[0],
        "inventory": refusal(lambda: foreign.list_artifacts(ref))[0],
    } == {
        "declare": "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY",
        "inventory": "WYRD_REGISTRY_404_CARD_NOT_FOUND",
    }

    probe = Probe(cards, wyrd_server, tmp_path / "prefix", "prefix-desk")
    code, _ = refusal(lambda: probe.play(("fs.read", {"path": "/inputs/x"})))
    assert code == "WYRD_VERIFICATION_400_INPUT_INVALID", "a prefix stops at a / boundary"

    probe = Probe(cards, wyrd_server, tmp_path / "denied", "denied-desk", {"tool": "fs.search"})
    [read, found, ungranted], record = probe.play(
        ("fs.read", {"path": "/inputs/guide.md"}),
        ("fs.search", {"query": "nothing"}),
        ("fs.extract", {"path": "/inputs/guide.md", "output_path": "/inputs/guide.md"}),
    )
    assert read.get("code") == DENIED, read
    assert found == {"matches": [], "truncated": False}
    assert ungranted.get("code") == DENIED, "a declared tool still needs its grant"
    undeclared = probe.state.run().observe.verify(
        probe.verifier, script=[{"tool": "fs.list", "arguments": {"path": "/inputs"}}]
    )
    [unselected] = cast("dict[str, Any]", step(undeclared, "probe").get("output"))["results"]
    assert unselected["code"] == "WYRD_AGENT_404_TOOL_NOT_IN_AGENT", unselected
    assert all(
        secret not in json.dumps(each.body) for each in receiver.to("/v1/chat/completions")[asked:]
    ), "no refused path hands the protected line to the model"
    assert tools_called(record)[:2] == ["fs.read", "fs.search"]


REFUND_AGENT = FIXTURES.parent / "examples/refund-agent"
"""The agent workflow guide's example: a refund agent whose remembered-order path skips its lookup."""


@pytest.fixture
def refund_reader(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fresh_telemetry_providers: None
) -> Iterator[WyrdTestServer]:
    """An empty directory holding only the refund agent program, on a server of its own, as `wyrd init` leaves it."""
    reader = tmp_path / "refund-agent"
    reader.mkdir()
    shutil.copy(REFUND_AGENT / "refund_agent.py", reader)
    monkeypatch.chdir(reader)
    monkeypatch.setenv("WYRD_CONFIG_HOME", str(tmp_path / "config"))
    with WyrdTestServer(verification_runtime=True, mutate_env=False) as server:
        monkeypatch.setenv("WYRD_SERVER_URL", server.base_url)
        monkeypatch.setenv("WYRD_GRPC_URL", server.grpc_url)
        monkeypatch.setenv("WYRD_API_KEY", server.tenant_admin_key())
        yield server


def test_docsite_agent_workflow_example(refund_reader: WyrdTestServer) -> None:
    printed = io.StringIO()
    with contextlib.redirect_stdout(printed):
        program = runpy.run_path("refund_agent.py", run_name="__main__")
    assert printed.getvalue() == (REFUND_AGENT / "output.txt").read_text()

    # Both replies are the same text; only the traces the program exported differ.
    complete, skipped = program["complete"], program["skipped"]
    assert complete.reply == skipped.reply
    assert [span["name"] for span in timeline(refund_reader, complete.trace)] == [
        "answer-refund",
        "look-up-order",
        "draft-reply",
    ]
    assert [span["name"] for span in timeline(refund_reader, skipped.trace)] == [
        "answer-refund",
        "draft-reply",
    ]


def test_docsite_investigate_example(refund_reader: WyrdTestServer) -> None:
    with contextlib.redirect_stdout(io.StringIO()):
        runpy.run_path("refund_agent.py", run_name="__main__")
    shutil.copy(REFUND_AGENT / "investigate.py", ".")
    printed = io.StringIO()
    with contextlib.redirect_stdout(printed):
        program = runpy.run_path("investigate.py", run_name="__main__")
    assert printed.getvalue() == (REFUND_AGENT / "investigate-output.txt").read_text()

    # The execution it found is the skipped run's, and reads refuse an unknown or foreign execution alike.
    assert program["details"]["outcome"]["evidence"]["reply"]["value"].startswith("Order 1042")
    with pytest.raises(WyrdError) as unknown:
        verify.Execution.connect("01a1ec29-0000-7000-8000-000000000000").details()
    assert unknown.value.code == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"
    foreign = WyrdClient(
        credential=refund_reader.bootstrap_service_in_tenant(
            refund_reader.seed_tenant("refund-foreigner"), ["admin"], name="refund-foreigner"
        )
    )
    with pytest.raises(WyrdError) as refused:
        verify.Execution.connect(program["execution_id"], client=foreign).details()
    assert refused.value.code == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"


def png(width: int, height: int, pixels: Sequence[tuple[int, int, int]]) -> bytes:
    """An 8-bit RGB PNG of ``pixels`` in row order, each row unfiltered."""

    def chunk(kind: bytes, data: bytes) -> bytes:
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    rows = b"".join(
        b"\x00"
        + bytes(channel for pixel in pixels[y * width : (y + 1) * width] for channel in pixel)
        for y in range(height)
    )
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")
    )


def png_pixels(data: bytes) -> tuple[int, int, list[tuple[int, ...]]]:
    """The width, height and RGB(A) pixels of an 8-bit non-interlaced PNG, every row filter undone."""
    assert data[:8] == b"\x89PNG\r\n\x1a\n"
    at, idat, header = 8, b"", b""
    while at < len(data):
        [length] = struct.unpack(">I", data[at : at + 4])
        kind, body = data[at + 4 : at + 8], data[at + 8 : at + 8 + length]
        if kind == b"IHDR":
            header = body
        elif kind == b"IDAT":
            idat += body
        at += 12 + length
    width, height, depth, color, _, _, interlace = struct.unpack(">IIBBBBB", header)
    assert (depth, interlace) == (8, 0) and color in (2, 6), header
    channels = 3 if color == 2 else 4
    stride = width * channels
    raw, previous, out = zlib.decompress(idat), bytearray(stride), []
    for y in range(height):
        kind, line = (
            raw[y * (stride + 1)],
            bytearray(raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)]),
        )
        for x in range(stride):
            left = line[x - channels] if x >= channels else 0
            up, corner = previous[x], previous[x - channels] if x >= channels else 0
            if kind == 1:
                line[x] = (line[x] + left) & 0xFF
            elif kind == 2:
                line[x] = (line[x] + up) & 0xFF
            elif kind == 3:
                line[x] = (line[x] + (left + up) // 2) & 0xFF
            elif kind == 4:
                estimate = left + up - corner
                nearest = min(
                    (abs(estimate - left), 0, left),
                    (abs(estimate - up), 1, up),
                    (abs(estimate - corner), 2, corner),
                )[2]
                line[x] = (line[x] + nearest) & 0xFF
        out.extend(tuple(line[x : x + channels]) for x in range(0, stride, channels))
        previous = line
    return width, height, out


PLOT_PIXELS = [
    (255, 0, 0),
    (0, 255, 0),
    (0, 0, 255),
    (9, 9, 9),
    (1, 2, 3),
    (4, 5, 6),
    (7, 8, 9),
    (250, 250, 250),
]
"""A 4 × 2 plot's pixels in row order, each distinct so a crop is checkable."""

PREDICTIONS = "id,label,score\n1,churn,0.91\n2,stay,0.12\n3,churn,0.77\n"
"""A published prediction table with one header row and three data rows."""

TRIAL_OUTPUTS = {"kind": "Artifact", "name": "trial-outputs", "version": "1.0.0"}
"""The exact Artifact ``outputs-desk`` mounts."""


def sent_images(bodies: Sequence[dict[str, Any]]) -> list[bytes]:
    """Every image the model was sent across ``bodies``, decoded from its ``data:`` URL, each once in order."""
    found: list[bytes] = []
    for body in bodies:
        for message in body["messages"]:
            content = message.get("content")
            for part in content if isinstance(content, list) else []:
                url = (
                    part.get("image_url", {}).get("url", "")
                    if part.get("type") == "image_url"
                    else ""
                )
                if url.startswith("data:image/png;base64,"):
                    image = base64.b64decode(url.split(",", 1)[1])
                    if image not in found:
                        found.append(image)
    return found


def test_artifacts_open_delivers_mounted_plot_pixels_and_table_cells(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    plot = png(4, 2, PLOT_PIXELS)
    source = tree(
        tmp_path / "source", {"plots/roc.png": plot, "tables/predictions.csv": PREDICTIONS}
    )
    cards.upload_artifact(source, pinned_upload("trial-outputs"))
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "outputs-desk")
    plot_file = {"artifact": {"card": TRIAL_OUTPUTS, "path": "plots/roc.png"}}
    table_file = {"artifact": {"card": TRIAL_OUTPUTS, "path": "tables/predictions.csv"}}
    asked = len(receiver.to("/v1/chat/completions"))

    [listed, whole, cropped, rows] = probe.play(
        ("artifacts.list_files", {"card": TRIAL_OUTPUTS}),
        ("artifacts.open", {"source": plot_file, "selection": {"image": {}}}),
        (
            "artifacts.open",
            {
                "source": {"workspace": {"path": "/inputs/outputs/plots/roc.png"}},
                "selection": {"image": {"crop": {"x": 1, "y": 0, "width": 2, "height": 2}}},
            },
        ),
        (
            "artifacts.open",
            {
                "source": table_file,
                "selection": {"table": {"columns": ["id", "score"], "limit": 2}},
            },
        ),
    )[0]
    bodies = [each.body for each in receiver.to("/v1/chat/completions")[asked:]]

    # Listing projects the stored inventory and transfers no original.
    digest = hashlib.sha256(plot).hexdigest()
    assert listed == {
        "files": [
            {
                "path": "plots/roc.png",
                "size_bytes": len(plot),
                "sha256": digest,
                "format": "png",
                "read_kinds": ["image"],
            },
            {
                "path": "tables/predictions.csv",
                "size_bytes": len(PREDICTIONS),
                "sha256": hashlib.sha256(PREDICTIONS.encode()).hexdigest(),
                "format": "csv",
                "read_kinds": ["table", "text"],
            },
        ],
        "next_cursor": None,
    }
    assert not sent_images(bodies[:2]), "listing sent the model no image"

    # The model receives the original plot's actual pixels, then the cropped region's.
    [original, region] = sent_images(bodies)
    assert original == plot
    assert png_pixels(region) == (
        2,
        2,
        [PLOT_PIXELS[1], PLOT_PIXELS[2], PLOT_PIXELS[5], PLOT_PIXELS[6]],
    )
    uid = whole["original"]["card"]["uid"]
    exact = {**TRIAL_OUTPUTS, "uid": uid}
    assert whole["original"] == {"card": exact, "path": "plots/roc.png"}
    assert (whole["sha256"], whole["size_bytes"], whole["format"]) == (digest, len(plot), "png")
    # An exact original's selected pixels carry the reference a Verdict cites them by.
    reference = whole["content"]["image"].pop("reference")
    assert reference and reference != cropped["content"]["image"].pop("reference")
    assert whole["content"] == {"image": {"width": 4, "height": 2, "mime_type": "image/png"}}
    assert whole["selection"] == {"image": {"crop": None}}
    assert whole["limitations"] == []
    assert cropped["source"] == {"workspace": {"path": "/inputs/outputs/plots/roc.png"}}
    assert cropped["original"] == {"card": exact, "path": "plots/roc.png"}
    assert cropped["sha256"] == digest
    assert cropped["selection"] == {"image": {"crop": {"x": 1, "y": 0, "width": 2, "height": 2}}}
    assert cropped["content"] == {"image": {"width": 2, "height": 2, "mime_type": "image/png"}}

    # The table arrives as its ordered projected cells with source row locators, and continues.
    assert rows["original"] == {"card": exact, "path": "tables/predictions.csv"}
    assert rows["content"]["table"]["columns"] == ["id", "score"]
    assert referenced(rows["content"]["table"]["rows"]) == [
        {"row": 2, "cells": ["1", "0.91"]},
        {"row": 3, "cells": ["2", "0.12"]},
    ]
    assert rows["next_cursor"]
    assert "0.91" in json.dumps(bodies[-1]["messages"]), "the model was sent the cells"
    [rest] = probe.play(
        (
            "artifacts.open",
            {"source": table_file, "selection": {"table": {"cursor": rows["next_cursor"]}}},
        )
    )[0]
    assert rest["content"]["table"]["columns"] == ["id", "score"]
    assert referenced(rest["content"]["table"]["rows"]) == [{"row": 4, "cells": ["3", "0.77"]}]
    assert rest["next_cursor"] is None


def visible_runs(query: RunQuery, count: int) -> None:
    """Wait until ``query`` finds ``count`` recording-complete Runs, as a reviewer's search would."""
    deadline = time.monotonic() + 60
    while len(search_runs(query).items) < count:
        assert time.monotonic() < deadline, f"{count} Runs never became searchable"
        time.sleep(0.25)


def test_a_reviewer_discovers_downloads_and_opens_a_prior_run_output(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    experiment = f"churn-review-{secrets.token_hex(4)}"
    plot = png(4, 2, PLOT_PIXELS)
    finished: RunQuery = {
        "experiment": experiment,
        "statuses": ["finished"],
    }

    def produce(name: str, table: str) -> str:
        outputs = tree(tmp_path / name, {"plots/roc.png": plot, "tables/predictions.csv": table})
        with start_run(experiment, run_name=name, source={"uri": f"jobs/{name}.py"}) as run:
            run.log_artifact(outputs, path="outputs")
        return run.run_id

    baseline = produce("baseline", "id,label,score\n1,stay,0.40\n")
    candidate = produce("candidate", PREDICTIONS)
    visible_runs(finished, 2)
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "review-desk")

    # The reviewer, given no prebound output, finds the latest finished Run and its outputs.
    [first, outputs, unmatched] = probe.play(
        ("experiments.search_runs", {**finished, "limit": 1}),
        ("experiments.list_artifacts", {"run_id": candidate}),
        ("experiments.search_runs", {**finished, "labels": {"commit": "absent"}}),
    )[0]
    [latest] = first["items"]
    assert latest["run_id"] == candidate
    assert latest["source"] == {"uri": "jobs/candidate.py"}, "the producing source is kept"
    assert unmatched["items"] == [], "no Run matches, so none is selected"
    assert [each["path"] for each in outputs["items"]] == [
        "outputs/plots/roc.png",
        "outputs/tables/predictions.csv",
    ]
    assert all(each["current"] is True for each in outputs["items"])
    produced = outputs["items"][0]["card_ref"]
    assert produced["kind"] == "Artifact" and produced["uid"]
    assert outputs["items"][1]["card_ref"] == produced

    # A Run finishing later never retargets the continuation; a new search selects it.
    late = produce("late", PREDICTIONS)
    visible_runs(finished, 3)
    [rest, fresh] = probe.play(
        ("experiments.search_runs", {**finished, "limit": 1, "cursor": first["next_cursor"]}),
        ("experiments.search_runs", {**finished, "limit": 1}),
    )[0]
    assert [run["run_id"] for run in rest["items"]] == [baseline]
    assert [run["run_id"] for run in fresh["items"]] == [late]

    # It lists the exact output's files, downloads originals into /work, and opens those copies.
    table = "/work/candidate/predictions.csv"
    [listed, downloaded, image, opened, again, written, changed] = probe.play(
        ("artifacts.list_files", {"card": produced}),
        (
            "artifacts.download",
            {"card": produced, "path": "tables/predictions.csv", "destination": table},
        ),
        (
            "artifacts.download",
            {"card": produced, "path": "plots/roc.png", "destination": "/work/roc.png"},
        ),
        (
            "artifacts.open",
            {"source": {"workspace": {"path": table}}, "selection": {"table": {"limit": 2}}},
        ),
        ("artifacts.download", {"card": produced, "path": "plots/roc.png", "destination": table}),
        ("fs.write", {"path": table, "content": "id,label,score\n9,stay,0.5\n"}),
        ("artifacts.open", {"source": {"workspace": {"path": table}}, "selection": {"table": {}}}),
    )[0]
    bodies = [each.body for each in receiver.to("/v1/chat/completions")]

    assert [each["path"] for each in listed["files"]] == ["plots/roc.png", "tables/predictions.csv"]
    digest = hashlib.sha256(PREDICTIONS.encode()).hexdigest()
    assert downloaded == {
        "path": table,
        "card": produced,
        "artifact_path": "tables/predictions.csv",
        "size_bytes": len(PREDICTIONS),
        "sha256": digest,
    }
    assert image["sha256"] == hashlib.sha256(plot).hexdigest()
    assert opened["original"] == {"card": produced, "path": "tables/predictions.csv"}
    assert opened["sha256"] == digest
    assert referenced(opened["content"]["table"]["rows"]) == [
        {"row": 2, "cells": ["1", "churn", "0.91"]},
        {"row": 3, "cells": ["2", "stay", "0.12"]},
    ]
    assert "0.91" in json.dumps(bodies[-1]["messages"]), "the model was sent the downloaded cells"
    assert tool_refusal(again) == (VALIDATION, "output_exists"), "a download never overwrites"
    assert written["path"] == table
    assert changed["original"] is None, "a modified copy is no longer the original"
    assert changed["sha256"] != digest
    assert changed["content"]["table"]["rows"] == [{"row": 2, "cells": ["9", "stay", "0.5"]}]


def gif(frames: Sequence[tuple[int, int, int]]) -> bytes:
    """An animated 2 × 2 GIF whose frames are each one solid colour, in order."""
    from PIL import Image

    images = [Image.new("RGB", (2, 2), colour) for colour in frames]
    buffer = io.BytesIO()
    images[0].save(buffer, format="GIF", save_all=True, append_images=images[1:])
    return buffer.getvalue()


def disposed_gif() -> bytes:
    """A 2 × 2 GIF: a blue frame, a red patch at (0, 0) disposed to background, then green at (1, 1)."""

    def frame(left: int, top: int, size: int, index: int, disposal: int) -> bytes:
        bits, width, codes = 0, 0, [code for _ in range(size * size) for code in (4, index)] + [5]
        for code in codes:
            bits |= code << width
            width += 3
        data = bits.to_bytes((width + 7) // 8, "little")
        control = b"\x21\xf9\x04" + bytes([disposal << 2]) + b"\x01\x00\x00\x00"
        descriptor = b"\x2c" + struct.pack("<4HB", left, top, size, size, 0)
        return control + descriptor + b"\x02" + bytes([len(data)]) + data + b"\x00"

    palette = bytes([0, 0, 255, 255, 0, 0, 0, 255, 0, 0, 0, 0])
    screen = b"GIF89a" + struct.pack("<2HBBB", 2, 2, 0x81, 0, 0) + palette
    return screen + frame(0, 0, 2, 0, 1) + frame(0, 0, 1, 1, 2) + frame(1, 1, 1, 2, 1) + b"\x3b"


def test_artifacts_open_reads_bounded_pages_frames_sheets_and_text_ranges(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    samples = FIXTURES / "cards/verifier_building_blocks/samples"
    many = {f"many/f{index:03}.txt": "x" for index in range(205)}
    source = tree(
        tmp_path / "mixed",
        {
            **many,
            "frames.gif": gif([(255, 0, 0), (0, 0, 255)]),
            "patched.gif": disposed_gif(),
            "report.pdf": THREE_PAGES.read_bytes(),
            "plot.pdf": (samples / "plot-pages.pdf").read_bytes(),
            "plot.tif": (samples / "plot-pages.tiff").read_bytes(),
            "book.xlsx": (samples / "sample.xlsx").read_bytes(),
            "page.html": "<h1>Scores</h1>\n<p>auc 0.91</p>\n",
            "notes.md": "line1\nline2\nline3\n",
            "wide.txt": "w" * 80_000,
            "large.csv": "id,score\n" + "".join(f"{row},0.{row % 10}\n" for row in range(20_000)),
        },
    )
    cards.upload_artifact(source, pinned_upload("mixed-outputs"))
    card = {"kind": "Artifact", "name": "mixed-outputs", "version": "1.0.0"}

    def at(path: str) -> dict[str, object]:
        return {"artifact": {"card": card, "path": path}}

    probe = Probe(cards, wyrd_server, tmp_path / "probe", "inspect-desk")
    asked = len(receiver.to("/v1/chat/completions"))
    results, record = probe.play(
        ("artifacts.list_files", {"card": card, "prefix": "many/"}),
        ("artifacts.list_files", {"card": card, "prefix": "many/", "limit": 200}),
        ("artifacts.open", {"source": at("frames.gif"), "selection": {"image": {"page": 2}}}),
        ("artifacts.open", {"source": at("frames.gif"), "selection": "auto"}),
        ("artifacts.open", {"source": at("report.pdf"), "selection": {"text": {"page": 3}}}),
        (
            "artifacts.open",
            {"source": at("book.xlsx"), "selection": {"table": {"sheet": "Refunds"}}},
        ),
        ("artifacts.open", {"source": at("page.html"), "selection": {"text": {}}}),
        (
            "artifacts.open",
            {"source": at("notes.md"), "selection": {"text": {"start": 2, "limit": 1}}},
        ),
        ("artifacts.open", {"source": at("large.csv"), "selection": {"table": {"limit": 2}}}),
        ("artifacts.open", {"source": at("wide.txt"), "selection": {"text": {}}}),
        ("artifacts.open", {"source": at("patched.gif"), "selection": {"image": {"page": 3}}}),
        ("artifacts.open", {"source": at("plot.pdf"), "selection": {"image": {"page": 2}}}),
        (
            "artifacts.open",
            {
                "source": at("plot.tif"),
                "selection": {
                    "image": {"page": 2, "crop": {"x": 2, "y": 0, "width": 2, "height": 1}}
                },
            },
        ),
        ("artifacts.open", {"source": at("plot.pdf"), "selection": {"image": {"page": 3}}}),
    )
    [first, widest, frame, auto, page, sheet, html, ranged, rows, wide] = results[:10]
    [patched, pdf_page, tiff_crop, missing_page] = results[10:]
    bodies = [each.body for each in receiver.to("/v1/chat/completions")[asked:]]

    # Listing pages at 50 by default and at most 200, continuing in path order.
    assert [each["path"] for each in first["files"]] == sorted(many)[:50]
    assert [each["path"] for each in widest["files"]] == sorted(many)[:200]
    assert first["next_cursor"] and widest["next_cursor"]

    # A GIF frame is decoded and sent as its own pixels; auto picks the file's first read kind.
    assert referenced([frame["content"]["image"]]) and frame["content"] == {
        "image": {"width": 2, "height": 2, "mime_type": "image/png"}
    }
    assert frame["selection"] == {"image": {"crop": None, "page": 2}}
    [second_frame] = sent_images(bodies[:4])
    assert png_pixels(second_frame) == (2, 2, [(0, 0, 255)] * 4)
    assert auto["selection"] == {"image": {"crop": None}}
    assert auto["content"]["image"]["width"] == 2

    # Documents read as located text; a sheet reads as a table; HTML as its text, never rendered.
    [unit] = page["content"]["text"]["units"]
    assert unit["locator"] == {"page": 3} and "14 days" in unit["text"]
    assert sheet["content"]["table"]["columns"] == ["Days", "B", "C", "D"]
    assert referenced(sheet["content"]["table"]["rows"]) == [
        {"row": 2, "cells": ["", "30", "", ""]},
        {"row": 3, "cells": ["", "", "#DIV/0!", ""]},
        {"row": 4, "cells": ["", "", "", "true"]},
    ]
    assert [each["text"] for each in html["content"]["text"]["units"]] == [
        "<h1>Scores</h1>",
        "<p>auc 0.91</p>",
    ]
    [ranged_unit] = ranged["content"]["text"]["units"]
    assert ranged_unit.pop("reference").startswith("ref-"), "an exact original's unit is citable"
    assert ranged_unit == {"locator": {"lines": {"start": 2, "end": 2}}, "text": "line2"}
    assert referenced(rows["content"]["table"]["rows"]) == [
        {"row": 2, "cells": ["0", "0.0"]},
        {"row": 3, "cells": ["1", "0.1"]},
    ]

    # A later GIF frame shows the earlier patch disposed of; PDF and TIFF pages arrive as pixels.
    [frame_three, rendered, cropped] = sent_images(bodies)[2:]
    clear, blue, green = (0, 0, 0, 0), (0, 0, 255, 255), (0, 255, 0, 255)
    assert png_pixels(frame_three) == (2, 2, [clear, blue, blue, green])
    assert patched["selection"] == {"image": {"crop": None, "page": 3}}
    assert pdf_page["format"] == "pdf"
    assert (
        pdf_page["sha256"] == hashlib.sha256((samples / "plot-pages.pdf").read_bytes()).hexdigest()
    )
    assert pdf_page["selection"] == {"image": {"crop": None, "page": 2}}
    assert referenced([pdf_page["content"]["image"]]) and pdf_page["content"] == {
        "image": {"width": 40, "height": 20, "mime_type": "image/png"}
    }
    _, _, page_pixels = png_pixels(rendered)
    assert (page_pixels[10 * 40 + 5], page_pixels[10 * 40 + 35]) == ((255, 0, 0), (255, 255, 255))
    assert tiff_crop["format"] == "tiff"
    assert tiff_crop["selection"]["image"]["page"] == 2
    assert png_pixels(cropped) == (2, 1, [(0, 0, 255), (0, 0, 255)])

    # Missing pages and oversized results are explicit refusals, never truncated or faked.
    assert tool_refusal(missing_page) == (VALIDATION, "image_page")
    assert tool_refusal(wide) == (VALIDATION, "result_limit")
    assert recorded_codes(record) == [VALIDATION, VALIDATION]

    # Continuations resume exactly, and a cursor never continues another listing or file.
    rest, more, after, stale_list, stale_table = probe.play(
        (
            "artifacts.list_files",
            {"card": card, "prefix": "many/", "cursor": widest["next_cursor"]},
        ),
        (
            "artifacts.open",
            {"source": at("notes.md"), "selection": {"text": {"cursor": ranged["next_cursor"]}}},
        ),
        (
            "artifacts.open",
            {"source": at("large.csv"), "selection": {"table": {"cursor": rows["next_cursor"]}}},
        ),
        (
            "artifacts.list_files",
            {"card": card, "prefix": "other/", "cursor": first["next_cursor"]},
        ),
        (
            "artifacts.open",
            {"source": at("notes.md"), "selection": {"table": {"cursor": rows["next_cursor"]}}},
        ),
    )[0]
    assert [each["path"] for each in rest["files"]] == sorted(many)[200:]
    assert rest["next_cursor"] is None
    [more_unit] = more["content"]["text"]["units"]
    assert more_unit.pop("reference").startswith("ref-"), "an exact original's unit is citable"
    assert more_unit == {"locator": {"lines": {"start": 3, "end": 3}}, "text": "line3"}
    assert referenced(after["content"]["table"]["rows"]) == [
        {"row": 4, "cells": ["2", "0.2"]},
        {"row": 5, "cells": ["3", "0.3"]},
    ]
    assert tool_refusal(stale_list) == (VALIDATION, "cursor")
    assert tool_refusal(stale_table)[0] == VALIDATION


def test_a_revoked_reviewer_cannot_reread_a_retained_output(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    plot = png(4, 2, PLOT_PIXELS)
    cards.upload_artifact(
        tree(tmp_path / "kept", {"plots/roc.png": plot}), pinned_upload("kept-outputs")
    )
    card = {"kind": "Artifact", "name": "kept-outputs", "version": "1.0.0"}
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "kept-desk")
    script = (
        (
            "artifacts.download",
            {"card": card, "path": "plots/roc.png", "destination": "/work/roc.png"},
        ),
        (
            "artifacts.open",
            {"source": {"workspace": {"path": "/work/roc.png"}}, "selection": {"image": {}}},
        ),
    )
    [downloaded, opened] = probe.play(*script)[0]
    assert downloaded["sha256"] == opened["sha256"] == hashlib.sha256(plot).hexdigest()
    asked = len(receiver.to("/v1/chat/completions"))

    wyrd_server.revoke_scoped_role(probe.role)
    calls = [{"tool": tool, "arguments": arguments} for tool, arguments in script]
    with pytest.raises(WyrdError) as revoked:
        probe.fresh().run().observe.verify(probe.verifier, script=calls)
    assert revoked.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
    assert len(receiver.to("/v1/chat/completions")) == asked, (
        "no model saw the retained bytes again"
    )


def test_a_reviewer_consumes_an_external_run_through_its_registered_server(
    cards: Cards,
    wyrd_server: WyrdTestServer,
    receiver: Receiver,
    other_tenant: str,
    tmp_path: Path,
) -> None:
    registered = cards.declare(
        verify.Mcp("mlflow", "1.0.0", transport="http", url=f"{receiver.url}/mcp")
    ).root
    uid = str(registered.uid)
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "external-desk")

    # Describing returns the contract bound for the attempt: twice the same
    # exact schemas from the server's single listing, the declared result
    # schema only where the server declares one, and no upstream call.
    served = len(receiver.to("/mcp"))
    script = [
        {"control": "wyrd_describe_tool", "arguments": {"tool": f"mlflow.{tool}"}}
        for tool in ("search_runs", "list_artifacts", "search_runs")
    ]
    described = step(probe.state.run().observe.verify(probe.verifier, script=script), "probe")
    assert described["status"] == "succeeded", described
    [runs, listing, again] = cast("dict[str, Any]", described.get("output"))["results"]
    assert runs["input_schema"] == {
        "type": "object",
        "properties": {"experiment": {"type": "string"}},
        "required": ["experiment"],
    }, runs
    assert runs["output_schema"] == MLFLOW_RUNS_SCHEMA, runs
    assert (runs["source"], runs["effect"]) == ("mlflow", "write"), runs
    assert again == runs, "the attempt's bound contract does not change"
    assert "output_schema" not in listing, listing
    methods = [each.body.get("method") for each in receiver.to("/mcp")[served:]]
    assert methods.count("tools/list") == 1, methods
    assert "tools/call" not in methods, "describing runs no upstream tool"
    assert described.get("tool_calls", []) == [], described

    run = {"run_id": MLFLOW_RUN}
    asked = len(receiver.to("/v1/chat/completions"))
    served = len(receiver.to("/mcp"))

    results, record = probe.play(
        ("mlflow.search_runs", {"experiment": "churn"}),
        ("mlflow.list_artifacts", run),
        ("mlflow.list_artifacts", {**run, "page_token": "page-2"}),
        ("mlflow.get_artifact", {**run, "path": "thumb.png"}),
        ("mlflow.get_artifact", {**run, "path": "roc.png"}),
        ("mlflow.get_artifact", {**run, "path": "scores.csv"}),
        ("mlflow.get_artifact", {**run, "path": "missing.png"}),
    )
    [found, first, rest, _, plot, scores, missing] = results
    bodies = [each.body for each in receiver.to("/v1/chat/completions")[asked:]]

    assert found == MLFLOW_RUNS
    assert (first, rest) == (MLFLOW_PAGES[None], MLFLOW_PAGES["page-2"]), (
        "upstream pages pass unchanged"
    )
    assert scores == MLFLOW_SCORES
    assert "0.12" in json.dumps(bodies[-1]["messages"]), "the model was sent the external cells"
    [thumb, shrunk] = sent_images(bodies)
    assert thumb == MLFLOW_THUMB, "an image within the result limit passes unchanged"
    width, height, _ = png_pixels(shrunk)
    assert (width, height) < (256, 256), "a plot past the result limit is shrunk, not refused"
    assert shrunk != MLFLOW_PLOT
    assert "downscaled" in plot
    assert "artifact not found" in json.dumps(missing)
    records = record.get("tool_calls", [])
    names = ["search_runs", "list_artifacts", "list_artifacts", *["get_artifact"] * 4]
    assert [each["tool"] for each in records] == [
        {"mcp_card_uid": uid, "tool": name} for name in names
    ]
    assert {json.dumps(each["mcp_card"], sort_keys=True) for each in records} == {
        json.dumps(
            {"kind": "Mcp", "name": "mlflow", "version": "1.0.0", "uid": uid}, sort_keys=True
        )
    }
    assert records[3]["output_sha256"] != records[4]["output_sha256"]
    assert ["error" in each for each in records] == [False] * 6 + [True]
    reached = [
        each for each in receiver.to("/mcp")[served:] if each.body.get("method") == "tools/call"
    ]
    assert [each.body["params"]["name"] for each in reached] == names
    assert MLFLOW_RUN not in [item.run_id for item in search_runs({"experiment": "churn"}).items], (
        "an external Run is never imported as a native Run"
    )

    handle = {"from_result": 0, "at": ["files", 0, "handle"]}
    asked = len(receiver.to("/v1/chat/completions"))

    [fetched, opened], _ = probe.play(
        ("mlflow.get_artifact", {"run_id": MLFLOW_RUN, "path": "report.csv"}),
        (
            "artifacts.open",
            {
                "source": {"external": {"handle": handle}},
                "selection": {"table": {"columns": ["score"]}},
            },
        ),
    )
    bodies = [each.body for each in receiver.to("/v1/chat/completions")[asked:]]

    # The fetch admits the server's file under a handle, naming its server, tool, URI and digest.
    digest = hashlib.sha256(MLFLOW_REPORT).hexdigest()
    mcp = {"kind": "Mcp", "name": "mlflow", "version": "1.0.0", "uid": str(registered.uid)}
    [file] = fetched["files"]
    assert file == {
        "handle": file["handle"],
        "mcp": mcp,
        "tool": "get_artifact",
        "uri": f"mlflow-artifacts:/{MLFLOW_RUN}/report.csv",
        "mime_type": "text/csv",
        "sha256": digest,
        "size_bytes": len(MLFLOW_REPORT),
    }
    assert "0.91,churn" not in json.dumps(bodies[1]["messages"]), "the fetch sent no file bytes"

    # Opening the handle reads the selected column of exactly those bytes and shows it to the model.
    assert opened["source"] == {"external": {"handle": file["handle"]}}
    assert (opened["external"], opened["original"]) == (file, None)
    assert (opened["sha256"], opened["format"]) == (digest, "csv")
    [held] = opened["limitations"]
    assert "held only while this step runs" in held, "an external file is never retained"
    assert opened["content"]["table"] == {
        "columns": ["score"],
        "rows": [{"row": 2, "cells": ["0.91"]}, {"row": 3, "cells": ["0.12"]}],
    }
    assert "0.12" in json.dumps(bodies[-1]["messages"])

    # Another run cannot read the handle: it names nothing there and no bytes reach its model.
    asked = len(receiver.to("/v1/chat/completions"))
    [elsewhere], record = probe.play(
        (
            "artifacts.open",
            {"source": {"external": {"handle": file["handle"]}}, "selection": "auto"},
        )
    )
    assert tool_refusal(elsewhere) == (VALIDATION, "external_source")
    assert recorded_codes(record) == [VALIDATION]
    later = json.dumps([each.body for each in receiver.to("/v1/chat/completions")[asked:]])
    assert "0.12" not in later and "churn" not in later

    # A hosted Agent in another tenant, reviewing through its own registration
    # of the same server, cannot read the handle either.
    foreign = client_of(
        wyrd_server,
        wyrd_server.bootstrap_service_in_tenant(other_tenant, ["admin"], name="external-foreigner"),
    )
    foreign_cards = Cards(foreign)
    configure_gateway(foreign)
    foreign_cards.declare(
        verify.Mcp("mlflow", "1.0.0", transport="http", url=f"{receiver.url}/mcp")
    )
    declare(foreign_cards, "cards/artifact_workspaces/external-desk.yaml")
    asked = len(receiver.to("/v1/chat/completions"))
    stolen = [
        {
            "tool": "artifacts.open",
            "arguments": {
                "source": {"external": {"handle": file["handle"]}},
                "selection": {"table": {}},
            },
        }
    ]
    crossed = (
        WyrdState.from_path(pull(foreign_cards, "external-desk", tmp_path / "foreign"), foreign)
        .run()
        .observe.verify("external-desk-check", script=stolen)
    )
    [refused] = cast("dict[str, Any]", step(crossed, "probe", foreign).get("output"))["results"]
    assert tool_refusal(refused) == (VALIDATION, "external_source")
    sent = json.dumps([each.body for each in receiver.to("/v1/chat/completions")[asked:]])
    assert sent != "[]", "tenant B's model was asked"
    assert "0.12" not in sent and "churn" not in sent and "image_url" not in sent

    narrow = wyrd_server.scoped_api_key(
        "external_narrow", grants({"tool": {"mcp_card_uid": uid, "tool": "search_runs"}})
    )
    asked = len(receiver.to("/v1/chat/completions"))
    served = len(receiver.to("/mcp"))
    result = (
        WyrdState.from_path(probe.bundle, WyrdClient(credential=narrow))
        .run()
        .observe.verify(
            probe.verifier,
            script=[{"tool": "mlflow.get_artifact", "arguments": {**run, "path": "roc.png"}}],
        )
    )
    [denied] = step(result, "probe").get("tool_calls", [])
    assert DENIED in denied.get("error", ""), denied
    assert [
        each for each in receiver.to("/mcp")[served:] if each.body.get("method") == "tools/call"
    ] == []
    assert sent_images([each.body for each in receiver.to("/v1/chat/completions")[asked:]]) == []


def test_each_requirement_applies_its_own_minimum_precision(
    cards: Cards, tmp_path: Path, receiver: Receiver
) -> None:
    configure_gateway(WyrdClient())
    declare(cards, "cards/artifact_workspaces/precision-desk.yaml")
    state = WyrdState.from_path(pull(cards, "precision-desk", tmp_path), WyrdClient())
    marker = f"MARKER-{secrets.token_hex(8)}"
    policy = verify.File(marked_policy(marker), format="pdf")
    whole = {"slot": "judge"}
    root = {"slot": "judge", "locator": {"json_pointer": ""}}
    located = {"slot": "judge", "locator": {"json_pointer": "/clause"}}
    passage = {**located, "quote": "Escalate immediately."}
    levels = ("source", "location", "passage")
    for citation, accepted in (
        (whole, levels[:1]),
        (root, levels[:1]),
        (located, levels[:2]),
        (passage, levels),
    ):
        judge = {**raw_judge(**citation), "clause": "Escalate immediately."}
        result = state.run().observe.verify("precision-check", judge=judge, policy=policy)
        assert result.verdict == ("passed" if accepted == levels else "inconclusive")
        saved = details(result.execution_id)["outcome"]["requirements"]
        assert {row["id"] for row in saved} == set(levels)
        for level in levels:
            live = requirement(result, level)
            [stored] = [row for row in saved if row["id"] == level]
            for row in (live, stored):
                assert row["outcome"] == ("passed" if level in accepted else "inconclusive")
                assert row.get("citations", []) == ([citation] if level in accepted else [])

    asked = len(receiver.to("/v1/chat/completions"))
    judge = raw_judge(("fs.read", RAW_READ), result=0, item=1)
    result = state.run().observe.verify("precision-check", judge=judge, policy=policy)
    assert result.verdict == "passed"
    assert len(judge_requests(receiver, asked)) == 6
    page = {"slot": "policy", "locator": {"page": 2}}
    saved = details(result.execution_id)["outcome"]["requirements"]
    for level in levels:
        expected = (
            {**page, "quote": f"Outages escalate with code {marker}."}
            if level == "passage"
            else page
        )
        [stored] = [row for row in saved if row["id"] == level]
        assert stored["citations"] == requirement(result, level)["citations"] == [expected]


def test_passage_open_requires_exact_displayed_text_without_a_workspace(
    cards: Cards, wyrd_server: WyrdTestServer, receiver: Receiver, tmp_path: Path
) -> None:
    probe = Probe(cards, wyrd_server, tmp_path / "probe", "passage-open")
    long_line = "é" * 1000 + "Z"
    report = tree(tmp_path / "source", {"notes.txt": long_line + "\n", "scores.csv": PREDICTIONS})
    metadata = pinned_upload("passage-report")
    uploaded = cards.upload_artifact(report, metadata)
    card = {"kind": "Artifact", **metadata}
    pinned = {**card, "uid": str(uploaded.uid)}
    text = {"text": {"start": 2, "limit": 1}}
    projected = {"table": {"columns": ["id", "score"], "limit": 1}}
    for path, selection, quote, accepted in (
        ("scores.csv", text, None, "1,churn,0.91"),
        ("scores.csv", text, "churn", "churn"),
        ("scores.csv", projected, None, None),
        ("scores.csv", projected, "churn", None),
        ("scores.csv", projected, "0.91", None),
        ("notes.txt", {"text": {}}, None, None),
        ("notes.txt", {"text": {}}, "é", None),
        ("notes.txt", {"text": {}}, "éZ", "éZ"),
    ):
        source = {"artifact": {"card": card, "path": path}}
        judge = raw_judge(
            ("artifacts.open", {"source": source, "selection": selection}),
            result=0,
            item=0,
            quote=quote,
        )
        asked = len(receiver.to("/v1/chat/completions"))
        result = probe.state.run().observe.verify(probe.verifier, judge=judge)
        requests = judge_requests(receiver, asked)
        [opened] = judge_returned(requests)
        assert opened["original"] == {"card": pinned, "path": path}
        line = 2 if path == "scores.csv" else 1
        locator = {"lines": {"start": line, "end": line}}
        if selection == projected:
            [unit] = opened["content"]["table"]["rows"]
            assert unit["row"] == line and unit["cells"] == ["1", "0.91"]
            assert "churn" not in json.dumps(opened)
        else:
            [unit] = opened["content"]["text"]["units"]
            assert unit["locator"] == locator
            assert unit["text"] == (long_line if path == "notes.txt" else "1,churn,0.91")
        assert unit["reference"]
        judged = requirement(result, "supported")
        saved = details(result.execution_id)["outcome"]
        [recorded] = saved["requirements"]
        assert result.verdict == judged["outcome"] == recorded["outcome"]
        assert recorded.get("citations") == judged.get("citations")
        assert recorded.get("rejected_citations") == judged.get("rejected_citations")
        if accepted is None:
            assert len(requests) == 3
            correction = requests[-1]["messages"][-1]
            assert correction["role"] == "user" and "citations[0]:" in correction["content"]
            assert unit["reference"] not in correction["content"]
            refused_passage(judged, "invalid citation")
            [rejected] = judged["rejected_citations"]
            assert rejected["citation"]["locator"] == locator and rejected["reason"]
            continue
        assert len(requests) == 2
        assert result.verdict == "passed" and "rejected_citations" not in judged
        [citation] = judged["citations"]
        slot = citation["slot"]
        assert citation == {"slot": slot, "locator": locator, "quote": accepted}
        assert saved["evidence"][slot] == {"kind": "artifact", "artifact": pinned, "path": path}
