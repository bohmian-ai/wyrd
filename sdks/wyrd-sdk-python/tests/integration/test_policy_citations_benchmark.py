"""The policy citations benchmark's Wyrd arm, end to end, with only the model mocked.

The arm's own Service, uploads and gateway deployment run against a
``WyrdTestServer`` whose OpenAI upstream is a local Responses mock: on its
first turn the analyst searches the raw active policy PDF in the evidence
view, then answers citing the reference the search returned, quoting it.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Generator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer

from benchmarks.policy_citations.corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    generate_policy_corpus,
)
from benchmarks.policy_citations.grader import ObservedCitation, grade_answer
from benchmarks.policy_citations.task import SYSTEM_INSTRUCTION, question_text
from benchmarks.policy_citations.wyrd_cited import (
    DOCUMENTS,
    TOOL_NAMES,
    WyrdCitedArm,
    deploy_provider,
    policy_service,
    upload_documents,
)

from ..upstream import Delivery, Receiver

pytestmark = pytest.mark.integration

MODEL = "gpt-6-luna"
"""The benchmark model; its OpenAI Responses prompt reaches the mock."""

CORPUS = generate_policy_corpus()

QUESTION = CORPUS.questions[0]
"""The buried-exception question, answered on page 18 of the active policy."""

[EXPECTED] = QUESTION.expected_locators


def analyst_turn(body: dict[str, Any]) -> dict[str, Any]:
    """The analyst's next Responses output item for request ``body``.

    With no tool output yet it searches the raw active policy through
    ``wyrd_tool`` for a phrase on one of the PDF's wrapped lines; once the
    search is back it answers ``QUESTION``'s expected value, citing the first
    match's issued reference and quoting the matched line.
    """
    outputs = [item for item in body["input"] if item.get("type") == "function_call_output"]
    if not outputs:
        search = {
            "query": "telemetry streams",
            "path": f"/inputs/{ACTIVE_POLICY_FILE}",
            "view": "evidence",
        }
        return {
            "type": "function_call",
            "id": "fc_search",
            "call_id": "policy-search",
            "name": "wyrd_tool",
            "arguments": json.dumps({"tool": "fs.search", "arguments": search}),
            "status": "completed",
        }
    [match, *_] = json.loads(outputs[-1]["output"])["matches"]
    verdict = {
        "outcome": "passed",
        "reason": "the active policy states it",
        "citations": [{"reference": match["reference"], "quote": match["text"]}],
        "data": {"status": "answered", "answer": QUESTION.expected_answer},
    }
    text = {"type": "output_text", "text": json.dumps(verdict), "annotations": []}
    return {
        "type": "message",
        "id": "msg_answer",
        "role": "assistant",
        "status": "completed",
        "content": [text],
    }


@contextmanager
def analyst() -> Generator[Receiver]:
    """Serve the analyst on ``/v1/responses`` until exit, yielding what it received."""
    server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
    received = Receiver(url=f"http://127.0.0.1:{server.server_address[1]}")

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            body = json.loads(self.rfile.read(int(self.headers["content-length"])))
            received.record(Delivery(self.path, dict(self.headers), body))
            answer = {
                "id": "resp_analyst",
                "object": "response",
                "created_at": 1,
                "model": MODEL,
                "status": "completed",
                "output": [analyst_turn(body)],
                "usage": {"input_tokens": 11, "output_tokens": 4, "total_tokens": 15},
            }
            payload = json.dumps(answer).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, format: str, *args: object) -> None:
            """Keep per-request access lines out of the test output."""

    server.RequestHandlerClass = Handler
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield received
    finally:
        server.shutdown()


def test_wyrd_arm_cites_the_raw_policy_its_first_search_returned(tmp_path: Path) -> None:
    with (
        analyst() as upstream,
        WyrdTestServer(
            mutate_env=False, verification_runtime=True, provider_base_url=upstream.url
        ) as server,
    ):
        client = WyrdClient(
            server_url=server.base_url, credential=server.api_key, grpc_url=server.grpc_url
        )
        deploy_provider(client, MODEL, "openai", "sk-mock")
        documents = upload_documents(client, CORPUS.write_to_dir(tmp_path))
        server.flush_bifrost(to="published")
        state = WyrdState.declare(policy_service(MODEL), client)
        try:
            answer = WyrdCitedArm(server, client, state, documents).ask(QUESTION)
        finally:
            state.shutdown()
        cards = Cards(client)
        inventories = {
            slot: [
                each["relative_path"]
                for ref in cards.list(kind="Artifact", name=card).refs
                for each in cards.list_artifacts(ref)
            ]
            for slot, (_, card) in DOCUMENTS.items()
        }
        [declared] = cards.list(kind="Agent", name="policy-citation-analyst").refs
        analyst_card = cards.get(declared)
        [checked] = cards.list(kind="Verifier", name="policy-qa").refs
        verifier = cards.get(checked).spec

    # The arm uploads the raw files only and declares search, read and code.run alone.
    assert inventories == {slot: [file] for slot, (file, _) in DOCUMENTS.items()}
    assert analyst_card.spec["tool_names"] == TOOL_NAMES == ["fs.search", "fs.read", "code.run"]
    # Every corpus file is mounted at its own path from its own input slot.
    [requirement] = verifier["requirements"]
    assert requirement["check"]["workspace"] == {
        f"/inputs/{ACTIVE_POLICY_FILE}": "inputs.policy_v2",
        f"/inputs/{SUPERSEDED_POLICY_FILE}": "inputs.policy_v1",
        f"/inputs/{FEE_SCHEDULE_FILE}": "inputs.fee_schedule",
    }, requirement
    assert {slot: verifier["inputs"][slot]["formats"] for slot in DOCUMENTS} == {
        "policy_v2": ["pdf"],
        "policy_v1": ["pdf"],
        "fee_schedule": ["csv"],
    }, verifier["inputs"]

    # Turn 1 carries the shared instruction and question, and offers no extraction.
    requests = [each.body for each in upstream.to("/v1/responses")]
    [first, answered] = requests
    assert first["instructions"] == SYSTEM_INSTRUCTION, first
    [asked] = [item for item in first["input"] if item.get("role") == "user"]
    assert asked["content"] == [{"type": "input_text", "text": question_text(QUESTION)}], asked
    assert all("fs.extract" not in json.dumps(each) for each in requests)

    # The first search reads the raw mounted PDF's page; the server validates the citation.
    [output] = [i for i in answered["input"] if i.get("type") == "function_call_output"]
    [hit, *_] = json.loads(output["output"])["matches"]
    assert (hit["path"], hit["source"]) == (
        f"/inputs/{ACTIVE_POLICY_FILE}",
        {"slot": "policy_v2", "locator": {"page": EXPECTED.page}},
    ), hit
    assert "Class II implantable device telemetry streams must be reported" in hit["text"], hit
    assert answer.error is None, answer.error
    assert answer.tool_calls == ("fs.search",)
    assert answer.rejected_citations_count == 0
    assert answer.citations == (
        ObservedCitation(
            ACTIVE_POLICY_FILE,
            page=EXPECTED.page,
            quote=hit["text"],
            server_validated=True,
        ),
    )
    assert "fs.extract" not in json.dumps(answer.transcript, default=str)
    graded = grade_answer(CORPUS, QUESTION, answer, model=MODEL, arm="wyrd_cited", trial=1)
    assert graded.answer_correct and graded.citations_valid and graded.citations_grounded
