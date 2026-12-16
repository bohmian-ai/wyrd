"""Session server, local receiver, and Card fixtures shared by the integration journeys.

The session ``WyrdTestServer`` exports ``WYRD_SERVER_URL``, ``WYRD_GRPC_URL``,
and ``WYRD_API_KEY`` the way a deployment's environment does, so SDK and CLI
calls in a test resolve them without arguments.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import re
import threading
import time
from collections.abc import Generator, Iterator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from wyrd.bifrost import Bifrost, TableConfig
from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway
from wyrd.operators import OperatorConnections
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer

from ..upstream import Delivery, Receiver, upstream
from .gateway.support import PROVIDER_KEY
from .support import (
    ASSESSMENT,
    BASELINE_TIMEOUT_SECONDS,
    FIXTURES,
    FRAME_CLAIM,
    HOLD_ARRIVED,
    HOLD_RELEASED,
    LIVE_REVIEW,
    ON_CALL_TOKEN,
    REPORT,
    UNBADGED_BASE64,
    QueryRow,
    Watch,
    binding_ids,
    client_of,
    declare,
    hydrated,
    prompt_of,
    pull,
    read_text,
    reset_telemetry_providers,
    service_key,
    shut_down_telemetry_providers,
    tool_results,
)
from .test_local_development import configure_gateway

AGREES = (
    '{"outcome":"passed","reason":"it agrees",'
    '"citations":[{"slot":"answer","locator":{"json_pointer":""}}]}'
)
"""The judge's Verdict for ``answer-judged``: passed, citing the whole answer."""

REPORT_SUPPORTED = (
    '{"outcome":"passed","reason":"the report matches its source",'
    '"citations":[{"slot":"report","locator":{"json_pointer":"/text"},"quote":null}]}'
)
"""The modular finance Service's report judge's Verdict: every report matches its source."""

AUDIT_PURPOSE = (
    '{"outcome":"passed","reason":"the release serves the appointed auditor",'
    '"citations":[{"slot":"release","locator":{"json_pointer":"/purpose"},"quote":null}],'
    '"data":{"audit_related":true}}'
)
"""The modular finance Service's purpose judge's Verdict, with its typed custom data."""

FOLLOWS = (
    '{"outcome":"passed","reason":"within the policy",'
    '"citations":[{"slot":"answer","locator":{"json_pointer":"/text"}}]}'
)
"""The policy judge's Verdict for an answer naming no scripted case: passed, citing its text."""

BREAKS = (
    '{"outcome":"failed","reason":"contradicts the policy",'
    '"citations":[{"slot":"answer","locator":{"json_pointer":"/text"}}]}'
)
"""The policy judge's Verdict for an answer containing ``REFUSE-POLICY``: failed, citing its text."""

UNCITED = '{"outcome":"passed","reason":"trust me","citations":[]}'
"""The policy judge's Verdict for an answer containing ``UNCITED``: a pass citing nothing."""

FOREIGN_CITE = (
    '{"outcome":"passed","reason":"see the note",'
    '"citations":[{"slot":"answer","locator":{"json_pointer":"/note"}}]}'
)
"""The policy judge's Verdict for ``JUDGE-FOREIGN-CITE``: a pass citing a pointer the answer lacks."""


LINE_ONE = {"slot": "answer", "locator": {"lines": {"start": 1, "end": 1}}}
"""A precise citation of the one line a single-word answer has."""

LINE_TWO = {"slot": "answer", "locator": {"lines": {"start": 2, "end": 2}}}
"""A precise citation of a line a single-word answer does not have."""

WHOLE_ANSWER = {"slot": "answer", "locator": None}
"""A citation of the whole answer, with no precise location."""

CITING = {
    "ready": ("passed", [LINE_TWO]),
    "empty": ("passed", []),
    "whole": ("passed", [WHOLE_ANSWER]),
    "precise": ("passed", [LINE_ONE]),
    "mixed": ("passed", [LINE_TWO, LINE_ONE]),
    "failing": ("failed", [LINE_TWO]),
    "unsure": ("inconclusive", [LINE_TWO]),
}
"""The citing judge's outcome and citations for each one-word answer it is shown."""


def citing_verdict(text: str) -> str:
    """The citing judge's Verdict for the one-word ``Report:`` a prompt carrying ``text`` shows."""
    [answer] = re.findall(r"Report: (\w+)", text)
    outcome, citations = CITING[answer]
    cited = [{**citation, "quote": None} for citation in citations]
    return json.dumps({"outcome": outcome, "reason": f"judged {answer}", "citations": cited})


def scored(text: str) -> str:
    """The scored judge's Verdict for a prompt carrying ``text``: a pass citing the answer text.

    Its custom data is a score and a category, which the judge's schema
    refuses on ``BAD-DATA`` and which exceeds the 65,536-byte bound on
    ``HUGE-DATA``.
    """
    data: dict[str, object] = {"score": 0.9, "category": "refund"}
    if "BAD-DATA" in text:
        data = {"score": "high", "category": "refund"}
    elif "HUGE-DATA" in text:
        data = {"score": 0.9, "category": "x" * 70_000}
    return json.dumps(
        {
            "outcome": "passed",
            "reason": "scored",
            "citations": [{"slot": "answer", "locator": {"json_pointer": "/text"}, "quote": None}],
            "data": data,
        }
    )


def routed(tool: str, arguments: object) -> dict:
    """The model's ``wyrd_tool`` call invoking selected ``tool`` with ``arguments``."""
    return {"name": "wyrd_tool", "arguments": json.dumps({"tool": tool, "arguments": arguments})}


READ_POLICY = {
    "role": "assistant",
    "content": None,
    "tool_calls": [
        {
            "id": "call-read-policy",
            "type": "function",
            "function": routed(
                "fs.extract", {"path": "/inputs/policy.pdf", "output_path": "/work/policy.json"}
            ),
        }
    ],
}
"""The refund reader's first turn: extract its workspace copy of the policy with ``fs.extract``."""


INVESTIGATE = {
    "role": "assistant",
    "content": None,
    "tool_calls": [
        {
            "id": id,
            "type": "function",
            "function": routed(tool, arguments),
        }
        for id, tool, arguments in (
            (
                "call-card",
                "cards.get",
                {
                    "card_ref": {
                        "kind": "Service",
                        "name": "policy-desk",
                        "version": "1.0.0",
                    }
                },
            ),
            (
                "call-query",
                "bifrost.query",
                {
                    "sql": "SELECT name FROM bifrost.traces.spans LIMIT 1",
                    "max_rows": 1,
                },
            ),
            ("call-code", "code.run", {"source": "6 * 7"}),
        )
    ],
}
"""The investigator's first turn: call the Card, Bifrost, and code tools at once.

The model invokes each selected tool by its dotted ID through ``wyrd_tool``.
"""

NESTED = (FIXTURES / "cards/verifier_building_blocks/programs/nested-investigation.py").read_text()
"""The Python a ``NESTED`` investigation runs through ``code.run``.

It reads the policy desk's Card, then queries Bifrost; a denied query is
caught by its catalog code and repaired with a second Card read. It prints
``query <allowed or code> repaired <whether the second read matched the first>``.
"""

REDUCE = (FIXTURES / "cards/verifier_building_blocks/programs/reduce-notes.py").read_text()
"""The Python a ``CODE`` ``evidence-reduction`` Agent runs through ``code.run``.

It lists the notes, reads each one, and searches the note over the limit,
then prints only the hits and the search's match count.
"""

OVER = "n07"
"""The one ``evidence-reduction`` note over the refund limit."""


def reduced(marker: str, messages: list[dict]) -> str:
    """The ``evidence-reduction`` Agent's answer once its ``REDUCE`` program returned.

    The step answers its hits; the check a failed Verdict citing, by the
    references the program printed, the note over the limit, with the same
    hits as data.
    """
    if marker == "REDUCE-STEP":
        return json.dumps({"hits": [OVER]})
    [ran] = [each for each in messages if each.get("role") == "tool"]
    printed = json.loads(json.loads(ran["content"])["output"])
    return json.dumps(
        {
            "outcome": "failed",
            "reason": "one note is over the limit",
            "citations": [{"reference": each, "quote": None} for each in printed["references"]],
            "data": {"hits": printed["hits"]},
        }
    )


def run_code(source: str) -> dict:
    """An assistant turn calling only ``code.run`` with ``source``."""
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [
            {
                "id": "call-code",
                "type": "function",
                "function": routed("code.run", {"source": source}),
            }
        ],
    }


REVIEWED = (
    '{"outcome":"passed","reason":"the spans were read",'
    '"citations":[{"slot":"traces","locator":{"json_pointer":"/0"}}]}'
)
"""The coding judge's Verdict once it read the spans: passed, citing the first trace ID."""


def live_query(trace_id: str) -> dict:
    """The coding judge's first turn: read ``trace_id``'s span names live with ``bifrost.query``."""
    sql = (
        "SELECT name FROM bifrost.traces.spans "
        f"WHERE trace_id = decode('{trace_id}', 'hex') ORDER BY name"
    )
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [
            {
                "id": "call-spans",
                "type": "function",
                "function": routed("bifrost.query", {"sql": sql, "max_rows": 10}),
            }
        ],
    }


BADGED = (
    '{"outcome":"passed","reason":"a badge is visible",'
    '"citations":[{"slot":"frame","locator":{"page":1}}]}'
)
"""The frame judge's Verdict for a frame showing a badge: passed, citing the frame as its one page."""

NO_BADGE = (
    '{"outcome":"failed","reason":"no badge is visible",'
    '"citations":[{"slot":"frame","locator":{"page":1}}]}'
)
"""The frame judge's Verdict for the frame showing no badge."""


MARKER = re.compile("MARKER-[0-9a-f]{16}")
"""The fresh source marker a handbook carries; no prompt or fixed reply ever holds one."""

READ_HANDBOOK = {
    "role": "assistant",
    "content": None,
    "tool_calls": [
        {
            "id": "call-handbook",
            "type": "function",
            "function": routed("fs.read", {"path": "/inputs/handbook.md", "view": "evidence"}),
        }
    ],
}
"""The handbook judge's first turn: read its mounted handbook's evidence view with ``fs.read``."""


def handbook_verdict(messages: list[dict]) -> str:
    """The handbook judge's Verdict once ``messages`` carry its ``fs.read`` result.

    It cites, by its issued reference, the one evidence unit holding a fresh
    ``MARKER``, and answers no Verdict when the call ID, path, or marker is
    absent or the read failed.
    """
    [read] = [each for each in messages if each.get("role") == "tool"]
    try:
        output = json.loads(read["content"])
    except ValueError:
        return "not a verdict"
    if read.get("tool_call_id") != "call-handbook" or output.get("path") != "/inputs/handbook.md":
        return "not a verdict"
    hits = [
        (unit, found)
        for unit in output.get("units", [])
        if (found := MARKER.search(unit["text"])) is not None
    ]
    if len(hits) != 1:
        return "not a verdict"
    [(unit, found)] = hits
    citation = {"reference": unit["reference"], "quote": None}
    reason = f"the handbook names {found[0]}"
    return json.dumps({"outcome": "passed", "reason": reason, "citations": [citation]})


def read_sharing_policy(text: str) -> dict:
    """The sharing-policy judge's first turn: ``fs.read`` the evidence view of the policy path its prompt in ``text`` names."""
    found = re.search(r"read (/inputs/[\w./-]+) with fs\.read", text, re.IGNORECASE)
    assert found is not None, "the judge's prompt names the policy it reads"
    path = found[1]
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [
            {
                "id": "call-policy",
                "type": "function",
                "function": routed("fs.read", {"path": path, "view": "evidence"}),
            }
        ],
    }


SUPPORT_AGENT = "You are a support agent."
"""The README support agent's system prompt, which the local model answers with ``SUPPORT_ANSWER``."""

SUPPORT_ANSWER = (
    "Refunds are possible within 30 days of purchase, so this order no longer qualifies."
)
"""The local model's reply as the README support agent."""

SUPPORT_JUDGE = "Does this support answer follow the policy?"
"""The README support judge's prompt: it fails an answer promising a guaranteed refund and passes every other."""


def support_verdict(text: str) -> str:
    """The README support judge's Verdict for the request ``text``, citing the answer."""
    broken = "guaranteed refund" in text
    return json.dumps(
        {
            "outcome": "failed" if broken else "passed",
            "reason": "the answer promises a refund the policy does not allow"
            if broken
            else "the answer follows the 30-day policy",
            "citations": [{"slot": "answer", "locator": {"json_pointer": ""}, "quote": None}],
        }
    )


FINANCE_POLICY_JUDGE = "Decide whether the company sharing policy permits sharing this report"
"""The finance release example judge's prompt, which the local model answers as the sharing-policy judge."""


def sharing_verdict(messages: list[dict], *, by_purpose: bool) -> str:
    """The sharing-policy judge's Verdict once ``messages`` carry its ``fs.read`` result.

    It is inconclusive for a release naming ``PROVIDER-UNCERTAIN``, fails one
    naming ``BANK-ACCOUNT-DEMO-001``, and otherwise passes; a decided Verdict
    cites the policy line permitting ``external-audit`` by its issued reference
    and quotes the report from its own prompt, wrongly at first and correctly
    once its citation is sent back.
    It answers no Verdict when the read carries no such line. When
    ``by_purpose``, as for the finance release judge, it passes only an
    ``external audit`` purpose, or a ``regulator request`` when that policy
    line also permits regulators, and cites the report without a quote.
    """
    release = json.dumps([each["content"] for each in messages if each.get("role") == "user"])
    [read] = [each for each in messages if each.get("role") == "tool"]
    try:
        output = json.loads(read["content"])
    except ValueError:
        return "the policy did not read"
    lines = [unit for unit in output.get("units", []) if "external-audit" in unit["text"]]
    if not lines:
        return "the policy did not read"
    # The first verdict quotes words the report does not hold; the judge
    # quotes it correctly once the citation correction arrives.
    corrected = sum(each.get("role") == "user" for each in messages) > 1
    quote = None if by_purpose else "Synthetic" if corrected else "Audited"
    citations = [
        {"reference": lines[0]["reference"], "quote": None},
        {"slot": "report", "locator": {"json_pointer": "/text"}, "quote": quote},
    ]
    if "PROVIDER-UNCERTAIN" in release:
        verdict = {
            "outcome": "inconclusive",
            "reason": "the policy does not settle this release",
            "citations": [],
        }
    elif "BANK-ACCOUNT-DEMO-001" in release:
        verdict = {
            "outcome": "failed",
            "reason": "the report names a bank account identifier, which the policy forbids",
            "citations": citations,
        }
    elif by_purpose and not (
        "external audit" in release
        or ("regulator request" in release and "regulator" in lines[0]["text"])
    ):
        verdict = {
            "outcome": "failed",
            "reason": "the policy does not permit sharing for this purpose",
            "citations": citations,
        }
    else:
        verdict = {
            "outcome": "passed",
            "reason": "the policy permits sharing for this purpose",
            "citations": citations,
        }
    return json.dumps(verdict)


def script_call(call: dict, index: int) -> dict:
    """An assistant turn making scripted ``call``, the ``index``-th of its script.

    A ``{"control", "arguments"}`` call asks that discovery control directly;
    a ``{"tool", "arguments"}`` call invokes the tool through ``wyrd_tool``.
    """
    function = (
        {"name": call["control"], "arguments": json.dumps(call["arguments"])}
        if "control" in call
        else routed(call["tool"], call["arguments"])
    )
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [{"id": f"probe-{index}", "type": "function", "function": function}],
    }


def quoted(value: object, returned: list[str]) -> object:
    """``value`` with each ``{"from_result": i, "at": [key, ...]}`` replaced by that value of ``returned[i]``."""
    if isinstance(value, dict) and "from_result" in value:
        found: Any = json.loads(returned[value["from_result"]])
        for key in value["at"]:
            found = found[key]
        return found
    if isinstance(value, dict):
        return {key: quoted(each, returned) for key, each in value.items()}
    return value


def probe_turn(messages: list[dict]) -> dict:
    """The file probe's next turn: the next call of its prompt's script, else every result.

    The prompt carries ``FS PROBE: <script>``, a JSON list of
    ``{"tool", "arguments"}`` calls made one per turn. An argument
    ``{"from_result": i, "at": [key, ...]}`` is replaced by that value of the
    ``i``-th tool result, so a call can quote what an earlier one returned.
    Once each has returned, the probe answers ``done`` with every tool
    message's content, decoded when it is JSON.
    """
    prompt = next(each["content"] for each in messages if each.get("role") == "user")
    script = json.loads(prompt.split("FS PROBE: ", 1)[1])
    returned = [each["content"] for each in messages if each.get("role") == "tool"]
    if len(returned) < len(script):
        call = script[len(returned)]
        arguments = quoted(call["arguments"], returned)
        return script_call({**call, "arguments": arguments}, len(returned))
    results: list[object] = []
    for content in returned:
        try:
            results.append(json.loads(content))
        except ValueError:
            results.append(content)
    return {"role": "assistant", "content": json.dumps({"done": True, "results": results})}


def judge_turn(messages: list[dict]) -> dict:
    """The evidence judge's next turn: the next call of its script, else a verdict citing its choices.

    The prompt carries ``FS JUDGE: <judge>``, a JSON object whose ``calls``
    are made one per turn as in ``probe_turn``, quoting earlier results the same way;
    ``from_result`` and ``result`` count only tool invocations, never discovery
    ``control`` calls. Once each has returned, the
    judge passes, citing each ``cite`` entry: a literal ``{"reference"}``, a
    direct ``{"slot", "locator"}``, or ``{"result", "item"}`` naming the
    reference of that tool result's match or unit, an ``artifacts.open``
    text unit, table row, or image included, or of a match a ``code.run``
    program printed as JSON, so it cites only what a tool actually returned;
    with ``"quote": true`` it quotes that item's text verbatim, or it supplies
    a literal string. On correction it repeats the verdict unless the
    script supplies replacement citations under ``repair``.
    """
    prompt = next(each["content"] for each in messages if each.get("role") == "user")
    judge = json.loads(prompt.split("FS JUDGE: ", 1)[1])
    answered = [each["content"] for each in messages if each.get("role") == "tool"]
    if len(answered) < len(judge["calls"]):
        call = judge["calls"][len(answered)]
        invoked = [
            content
            for content, made in zip(answered, judge["calls"], strict=False)
            if "control" not in made
        ]
        return script_call({**call, "arguments": quoted(call["arguments"], invoked)}, len(answered))
    raw = [
        content
        for content, made in zip(answered, judge["calls"], strict=True)
        if "control" not in made
    ]
    returned = [json.loads(each) for each in raw]
    citations = []
    corrected = sum(each.get("role") == "user" for each in messages) > 1
    for cite in judge.get("repair", judge["cite"]) if corrected else judge["cite"]:
        if "reference" in cite:
            citations.append({"reference": cite["reference"], "quote": None})
            continue
        if "slot" in cite:
            citations.append({"locator": None, "quote": None, **cite})
            continue
        found = returned[cite["result"]]
        if "output" in found:
            found = json.loads(found["output"])
        content = found.get("content", {})
        opened = (
            content.get("text", {}).get("units")
            or content.get("table", {}).get("rows")
            or ([content["image"]] if "image" in content else [])
        )
        item = found.get("matches", found.get("units", opened))[cite["item"]]
        quote = cite.get("quote")
        if quote is True:
            quote = item["text"]
        citations.append({"reference": item["reference"], "quote": quote})
    verdict = {
        **judge.get("fields", {}),
        "outcome": judge.get("outcome", "passed"),
        "reason": "the cited evidence supports the claim",
        "citations": citations,
    }
    return {"role": "assistant", "content": json.dumps(verdict)}


def calls(*script: tuple[str, str, object]) -> dict:
    """An assistant turn calling each ``(id, tool, arguments)`` at once."""
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [
            {
                "id": id,
                "type": "function",
                "function": routed(tool, arguments),
            }
            for id, tool, arguments in script
        ],
    }


DONE = {"role": "assistant", "content": '{"done":true}'}
"""A ``report-pipeline`` Agent's final answer."""


def drafter_turn(messages: list[dict]) -> dict:
    """The ``report-pipeline`` drafter's next turn.

    It writes the report twice, writes a tree with a nested Unicode, spaced
    filename and an empty directory, publishes the report, the tree, the
    ``ASSESSMENT``, and an explicit ``null``, then mutates its scratch and
    tries every refused publication and write before it finishes.
    """
    turn = sum(1 for each in messages if each.get("role") == "assistant")
    if turn == 0:
        return calls(("w1", "fs.write", {"path": "/work/report.md", "content": "draft v1"}))
    if turn == 1:
        return calls(
            ("w2", "fs.write", {"path": "/work/report.md", "content": REPORT}),
            ("w3", "fs.write", {"path": "/work/tree/a.md", "content": "alpha"}),
            ("w4", "fs.write", {"path": "/work/tree/nested dir/é b.md", "content": "beta"}),
            ("w5", "code.run", {"source": "import os\nos.makedirs('/work/tree/empty')"}),
        )
    if turn == 2:
        return calls(
            ("r1", "fs.read", {"path": "/work/report.md"}),
            ("p-report", "publish", {"name": "report", "path": "/work/report.md"}),
            ("p-tree", "publish", {"name": "tree", "path": "/work/tree"}),
            ("p-assessment", "publish", {"name": "assessment", "value": ASSESSMENT}),
            ("p-nothing", "publish", {"name": "nothing", "value": None}),
        )
    if turn == 3:
        return calls(
            ("w6", "fs.write", {"path": "/work/report.md", "content": "mutated after publishing"}),
            ("x-conflict", "publish", {"name": "report", "value": 1}),
            ("x-both", "publish", {"name": "both", "path": "/work/report.md", "value": 1}),
            ("x-neither", "publish", {"name": "neither"}),
            ("x-name", "publish", {"name": "bad name!", "value": 1}),
            ("x-missing", "publish", {"name": "ghost", "path": "/work/missing.md"}),
            ("x-inputs", "publish", {"name": "foreign", "path": "/inputs/report.md"}),
            ("x-escape", "publish", {"name": "escape", "path": "/work/../etc"}),
            (
                "x-forged",
                "publish",
                {"name": "forged", "value": 1, "attempt": 9, "step_id": "consume"},
            ),
            ("x-write-inputs", "fs.write", {"path": "/inputs/x.md", "content": "x"}),
            ("x-write-escape", "fs.write", {"path": "/work/../x.md", "content": "x"}),
        )
    return DONE


def consumer_turn(messages: list[dict]) -> dict:
    """The ``report-pipeline`` consumer's next turn.

    It reads each mounted publication and the collection manifest, then the
    report through the manifest entry's path, and finishes.
    """
    turn = sum(1 for each in messages if each.get("role") == "assistant")
    if turn == 0:
        return calls(
            ("c-report", "fs.read", {"path": "/inputs/report.md"}),
            ("c-tree", "fs.list", {"path": "/inputs/tree"}),
            ("c-assessment", "fs.read", {"path": "/inputs/assessment.json"}),
            ("c-nothing", "fs.read", {"path": "/inputs/nothing.json"}),
            ("c-manifest", "fs.read", {"path": "/inputs/all/manifest.json"}),
        )
    if turn == 1:
        try:
            manifest = json.loads(read_text(tool_results(messages)["c-manifest"] or {}))
            [entry] = [each["path"] for each in manifest["entries"] if each["name"] == "report"]
        except (KeyError, TypeError, ValueError):
            entry = "missing"
        return calls(("c-entry", "fs.read", {"path": f"/inputs/all/{entry}"}))
    return DONE


GARBLED = {"garbled": True}
"""An undecodable provider reply: a body that is no Chat Completions response."""

PLANS = (
    ("NEITHER", {"security": False, "style": False}),
    ("SECURITY-ONLY", {"security": True, "style": False}),
    ("BOTH", {"security": True, "style": True}),
    ("UNDECIDED", {"security": None, "style": False}),
    ("FORGOTTEN", {"style": False}),
    ("SILENT", {"security": True, "style": False}),
)
"""The planner's decision for the first question marker its prompt carries."""


def answer(value: object) -> dict:
    """A final answer carrying ``value`` as JSON."""
    return {"role": "assistant", "content": json.dumps(value)}


def orchestration_turn(text: str, messages: list[dict]) -> dict | None:
    """The ``orchestration-desk`` Agents' next turn, or ``None`` for an undecodable reply.

    The planner decides by the question's marker and breaks without one. The
    generalist and security specialist publish their account (a ``SILENT``
    security specialist finishes without one), the stylist
    publishes a partial draft and then breaks, the consolidator reads every
    collection's manifest, and the quoter reads the security account. The
    ``CANCEL-HELD`` generalist holds its reply until the test releases it.
    A section reviewer publishes its section and index, the polisher scores
    each section by its round, the escalation publishes a note and then
    breaks, the summarizer reads both collections, publishes a summary, and
    scores it by its iteration index, and the document judge passes, citing
    the document's title.
    """
    turn = sum(1 for each in messages if each.get("role") == "assistant")
    prompt = prompt_of(messages)
    if "CONSOLIDATE:" in text:
        if turn:
            return DONE
        names = ("extra",) if "SPEC-" in text else ("general", "security", "style")
        return calls(
            *((f"c-{name}", "fs.read", {"path": f"/inputs/{name}/manifest.json"}) for name in names)
        )
    if "PLAN:" in text:
        plan = next((plan for marker, plan in PLANS if marker in text), None)
        return None if plan is None else {"role": "assistant", "content": json.dumps(plan)}
    if "GENERAL:" in text or "SECURITY:" in text:
        if "CANCEL-HELD" in text:
            HOLD_ARRIVED.set()
            HOLD_RELEASED.wait(300)
        focus = "general" if "GENERAL:" in text else "security"
        if turn or (focus == "security" and "SILENT" in text):
            return DONE
        return calls(("s-publish", "publish", {"name": "account", "value": {"focus": focus}}))
    if "STYLE:" in text:
        if turn:
            return None
        return calls(("s-draft", "publish", {"name": "draft", "value": {"partial": True}}))
    if "BOOTSTRAP:" in text:
        return answer({"done": True})
    if "COMPARE:" in text:
        agree = False if "ADMIT" in text else None if "BLOCK" in text else True
        return answer({"agree": agree})
    if "EXTRA:" in text:
        if turn:
            return DONE
        return calls(("e-publish", "publish", {"name": "account", "value": {"extra": True}}))
    if "SECTION:" in text:
        found = re.search(r"SECTION: (.*?) at=(\d+)", prompt)
        section, at = (found[1], int(found[2])) if found else ("", -1)
        if turn:
            return DONE
        return calls(
            ("d-account", "publish", {"name": "account", "value": {"section": section, "at": at}})
        )
    if "POLISH:" in text:
        found = re.search(r"POLISH: (.*?) item=\S* round=(\d+)", prompt)
        section, round = (found[1], int(found[2])) if found else ("", 0)
        return answer({"score": round, "text": f"{section} v{round}"})
    if "ESCALATE:" in text:
        if turn:
            return None
        return calls(("x-note", "publish", {"name": "note", "value": {"escalated": True}}))
    if "SUMMARIZE:" in text:
        found = re.search(r"index=(\d+)", prompt)
        index = int(found[1]) if found else -1
        if turn == 0:
            return calls(
                ("m-accounts", "fs.read", {"path": "/inputs/accounts/manifest.json"}),
                ("m-escalation", "fs.read", {"path": "/inputs/escalation/manifest.json"}),
            )
        if turn == 1:
            return calls(("m-summary", "publish", {"name": "summary", "value": {"version": index}}))
        return answer({"score": index, "text": f"summary v{index}"})
    if "JUDGE-DOC:" in text:
        return answer(
            {
                "outcome": "passed",
                "reason": "the summary names the report",
                "citations": [{"slot": "document", "locator": {"json_pointer": "/title"}}],
            }
        )
    if turn:
        return DONE
    return calls(("q-read", "fs.read", {"path": "/inputs/security.json"}))


ORCHESTRATION = (
    "CONSOLIDATE:",
    "PLAN:",
    "GENERAL:",
    "SECURITY:",
    "STYLE:",
    "BOOTSTRAP:",
    "COMPARE:",
    "EXTRA:",
    "SECTION:",
    "POLISH:",
    "ESCALATE:",
    "SUMMARIZE:",
    "JUDGE-DOC:",
    "QUOTE:",
)
"""The prompt markers ``orchestration_turn`` scripts."""


MLFLOW_RUN = "remote-mlflow-fixture"
MLFLOW_RUNS = {"cells": [[MLFLOW_RUN, 0.91]]}
"""What the session's ``mlflow`` MCP server returns from ``search_runs``."""

MLFLOW_RUNS_SCHEMA = {
    "type": "object",
    "properties": {
        "cells": {
            "type": "array",
            "items": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "number"}]},
        }
    },
    "required": ["cells"],
}
"""The result schema the ``mlflow`` server declares for ``search_runs``; its other tools declare none."""


def mlflow_png(size: int) -> bytes:
    """A ``size`` × ``size`` RGB PNG of poorly compressible pixels, the same on every call."""
    from PIL import Image

    raw = hashlib.shake_256(b"mlflow-plot").digest(size * size * 3)
    buffer = io.BytesIO()
    Image.frombytes("RGB", (size, size), raw).save(buffer, format="PNG")
    return buffer.getvalue()


MLFLOW_PLOT = mlflow_png(256)
"""The external Run's ``roc.png``: larger than one tool result may carry."""

MLFLOW_THUMB = mlflow_png(4)
"""The external Run's ``thumb.png``: small enough to pass unchanged."""

MLFLOW_SCORES = {"columns": ["id", "score"], "rows": [["1", "0.91"], ["2", "0.12"]]}
"""The external Run's ``scores.csv`` as the server's own structured table."""

MLFLOW_REPORT = b"id,score,label\n1,0.91,churn\n2,0.12,stay\n"
"""The external Run's ``report.csv``, which the server returns as an embedded file."""

MLFLOW_PAGES = {
    None: {"files": [{"path": "roc.png"}, {"path": "thumb.png"}], "next_page_token": "page-2"},
    "page-2": {"files": [{"path": "scores.csv"}], "next_page_token": None},
}
"""``list_artifacts`` pages of the external Run, keyed by the upstream page token."""


def mlflow_call(params: dict) -> dict:
    """The ``mlflow`` server's ``tools/call`` result for ``params``.

    ``search_runs`` answers ``MLFLOW_RUNS``; ``list_artifacts`` pages the
    Run's files by its own ``page_token``; ``get_artifact`` returns a plot as
    image content, the score table as structured content and the report as an
    embedded CSV resource, and reports a path it does not hold as a tool error.
    """
    arguments = params.get("arguments") or {}

    def structured(value: dict) -> dict:
        return {
            "content": [{"type": "text", "text": json.dumps(value)}],
            "structuredContent": value,
        }

    def image(data: bytes) -> dict:
        encoded = base64.b64encode(data).decode()
        return {"content": [{"type": "image", "data": encoded, "mimeType": "image/png"}]}

    if params.get("name") == "list_artifacts":
        return structured(MLFLOW_PAGES[arguments.get("page_token")])
    if params.get("name") == "get_artifact":
        files = {"roc.png": image(MLFLOW_PLOT), "thumb.png": image(MLFLOW_THUMB)}
        if arguments.get("path") == "scores.csv":
            return structured(MLFLOW_SCORES)
        if arguments.get("path") == "report.csv":
            blob = {
                "uri": f"mlflow-artifacts:/{arguments.get('run_id')}/report.csv",
                "mimeType": "text/csv",
                "blob": base64.b64encode(MLFLOW_REPORT).decode(),
            }
            return {"content": [{"type": "resource", "resource": blob}]}
        return files.get(
            arguments.get("path"),
            {"content": [{"type": "text", "text": "artifact not found"}], "isError": True},
        )
    return structured(MLFLOW_RUNS)


def mcp_reply(body: dict) -> tuple[int, dict]:
    """The session's ``mlflow`` MCP server's JSON-RPC status and answer to ``body``.

    It offers ``search_runs``, declaring ``MLFLOW_RUNS_SCHEMA`` as its result,
    ``list_artifacts`` and ``get_artifact``, answered by ``mlflow_call``; a notification is accepted with no answer. It speaks the
    ``initialize`` handshake only and refuses any other method as unknown, which
    is how a client recognizes a server that predates ``server/discover``.
    """
    if "id" not in body:
        return 202, {}
    results = {
        "initialize": {
            "protocolVersion": body.get("params", {}).get("protocolVersion"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mlflow", "version": "1.0.0"},
        },
        "tools/list": {
            "tools": [
                {
                    "name": "search_runs",
                    "description": "Search an experiment's runs.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"experiment": {"type": "string"}},
                        "required": ["experiment"],
                    },
                    "outputSchema": MLFLOW_RUNS_SCHEMA,
                },
                {
                    "name": "list_artifacts",
                    "description": "List one page of a run's artifact files.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "run_id": {"type": "string"},
                            "page_token": {"type": "string"},
                        },
                        "required": ["run_id"],
                    },
                },
                {
                    "name": "get_artifact",
                    "description": "Fetch one of a run's artifact files.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"run_id": {"type": "string"}, "path": {"type": "string"}},
                        "required": ["run_id", "path"],
                    },
                },
            ]
        },
        "tools/call": mlflow_call(body.get("params", {})),
    }
    answer = (
        {"result": results[body["method"]]}
        if body["method"] in results
        else {"error": {"code": -32601, "message": "Method not found"}}
    )
    return 200, {"jsonrpc": "2.0", "id": body["id"], **answer}


SLOW_SECONDS = 15.0
"""How long the ``SLOW-READER`` reader waits to answer, past its step's five-second deadline."""


def completion(body: dict) -> tuple[int, dict]:
    """The local model's Chat Completions status and reply to ``body``.

    The refund reader fails its provider on ``PROVIDER-DOWN``, breaks its
    schema on ``OFF-SCHEMA``, and answers after ``SLOW_SECONDS`` on
    ``SLOW-READER``; otherwise it first calls ``fs.extract`` and, once the tool
    result is back, answers a 100-dollar limit. The investigator calls each
    of its tools once and finishes once the results are back; a ``NESTED``
    investigation and each ``evidence-reduction`` Agent in ``CODE`` mode call
    only ``code.run`` with ``NESTED`` or ``REDUCE`` and then finish, the
    latter answering ``reduced``. The coding
    judge reads the trace's spans live through ``bifrost_query`` and passes,
    citing the first trace ID, once the read is back. The frame judge fails
    the frame carrying ``UNBADGED_BASE64`` and passes every other. The policy
    judge (its prompt carries ``Rules:``) fails ``REFUSE-POLICY``, passes
    ``UNCITED`` without a citation, answers ``JUDGE-MALFORMED`` with no
    Verdict, answers ``JUDGE-REPAIRED`` with no Verdict until it is asked to
    correct its reply, cites a foreign pointer on ``JUDGE-FOREIGN-CITE``, and
    otherwise passes citing the answer text. The scored judge (its prompt carries
    ``SCORE:``) answers ``scored``, and the citing judge (``CITING JUDGE``)
    answers ``citing_verdict``. The handbook judge reads its mount and
    answers ``handbook_verdict``, and the sharing-policy judge (its prompt
    carries ``POLICY JUDGE``), like the finance release example's judge, reads
    its mount and answers ``sharing_verdict``; the
    modular finance Service's judges answer ``REPORT_SUPPORTED`` and
    ``AUDIT_PURPOSE``; the file probe plays ``probe_turn`` and the evidence judge
    ``judge_turn``; the
    ``report-pipeline`` drafter and consumer play ``drafter_turn`` and
    ``consumer_turn``; the ``orchestration-desk`` Agents play
    ``orchestration_turn``. The mlflow judge (``MLFLOW JUDGE``) calls the
    registered server's ``search_runs`` once and passes once the result is
    back. The README support agent answers
    ``SUPPORT_ANSWER`` and its judge answers ``support_verdict``. Every other
    judge agrees.
    """
    text = json.dumps(body)
    returned = any(message.get("role") == "tool" for message in body.get("messages", []))
    if SUPPORT_AGENT in text:
        message = {"role": "assistant", "content": SUPPORT_ANSWER}
    elif SUPPORT_JUDGE in text:
        message = {"role": "assistant", "content": support_verdict(text)}
    elif "POLICY JUDGE" in text or FINANCE_POLICY_JUDGE in text:
        message = (
            {
                "role": "assistant",
                "content": sharing_verdict(
                    body["messages"], by_purpose=FINANCE_POLICY_JUDGE in text
                ),
            }
            if returned
            else read_sharing_policy(text)
        )
    elif "accurately summarizes the source" in text:
        message = {"role": "assistant", "content": REPORT_SUPPORTED}
    elif "specific financial-audit need" in text:
        message = {"role": "assistant", "content": AUDIT_PURPOSE}
    elif "MLFLOW JUDGE" in text:
        message = (
            {"role": "assistant", "content": UNCITED}
            if returned
            else calls(("search-0", "mlflow.search_runs", {"experiment": "churn"}))
        )
    elif "REFUND RULES" in text:
        if "PROVIDER-DOWN" in text:
            return 500, {}
        message = (
            {"role": "assistant", "content": '{"max_refund":100}'} if returned else READ_POLICY
        )
        if "OFF-SCHEMA" in text:
            message = {"role": "assistant", "content": '{"wrong":1}'}
        elif "SLOW-READER" in text:
            time.sleep(SLOW_SECONDS)
            message = {"role": "assistant", "content": '{"max_refund":100}'}
    elif "HANDBOOK JUDGE" in text:
        message = (
            {"role": "assistant", "content": handbook_verdict(body["messages"])}
            if returned
            else READ_HANDBOOK
        )
    elif "FS JUDGE: " in text:
        if "PROVIDER-DOWN" in text:
            return 500, {}
        message = judge_turn(body["messages"])
    elif "FS PROBE: " in text:
        message = probe_turn(body["messages"])
    elif "INVESTIGATE: NESTED" in text:
        done = {"role": "assistant", "content": '{"done":true}'}
        message = done if returned else run_code(NESTED)
    elif "REDUCE-" in text:
        [marker] = [each for each in ("REDUCE-STEP", "REDUCE-CHECK") if f"{each}: CODE" in text]
        message = (
            {"role": "assistant", "content": reduced(marker, body["messages"])}
            if returned
            else run_code(REDUCE)
        )
    elif "INVESTIGATE" in text:
        message = {"role": "assistant", "content": '{"done":true}'} if returned else INVESTIGATE
    elif FRAME_CLAIM in text:
        content = NO_BADGE if UNBADGED_BASE64 in text else BADGED
        message = {"role": "assistant", "content": content}
    elif LIVE_REVIEW in text:
        [trace_id, *_] = re.findall("[0-9a-f]{32}", text)
        message = {"role": "assistant", "content": REVIEWED} if returned else live_query(trace_id)
    elif "DRAFT: " in text:
        message = drafter_turn(body["messages"])
    elif "CONSUME: " in text:
        message = consumer_turn(body["messages"])
    elif any(marker in text for marker in ORCHESTRATION):
        turned = orchestration_turn(text, body["messages"])
        if turned is None:
            return 200, GARBLED
        message = turned
    elif "SCORE:" in text:
        message = {"role": "assistant", "content": scored(text)}
    elif "CITING JUDGE" in text:
        message = {"role": "assistant", "content": citing_verdict(text)}
    else:
        content = AGREES
        if "Judge whether" in text:
            # The built-in verdict format requires every citation to carry ``quote``.
            content = AGREES.replace("}]}", ',"quote":null}]}')
        if "Rules:" in text:
            content = FOLLOWS
            for marker, verdict in (
                ("REFUSE-POLICY", BREAKS),
                ("UNCITED", UNCITED),
                ("JUDGE-MALFORMED", "not a verdict"),
                ("JUDGE-REPAIRED", FOLLOWS if "was not accepted" in text else "not a verdict"),
                ("JUDGE-FOREIGN-CITE", FOREIGN_CITE),
            ):
                if marker in text:
                    content = verdict
        message = {"role": "assistant", "content": content}
    return 200, {
        "id": "chatcmpl-judge",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-test",
        "choices": [{"index": 0, "finish_reason": "stop", "message": message}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8},
    }


@pytest.fixture
def fresh_telemetry_providers(monkeypatch: pytest.MonkeyPatch) -> Generator[None]:
    """Unset OpenTelemetry's once-only global providers for one test, then shut down the ones it installed.

    Request it before any state that starts telemetry, so the state shuts down first.
    """
    reset_telemetry_providers(monkeypatch)
    yield
    shut_down_telemetry_providers()


@contextmanager
def serving(delay: float = 0.0) -> Generator[Receiver]:
    """Serve the local model provider, Operator hook endpoint and ``/mcp`` server until exit.

    With a ``delay``, each judge call is recorded on arrival and answered
    ``delay`` seconds later, so a test can hold judgments in flight. Without
    one, each call is recorded once answered, or once the caller abandons it.
    A request carrying a fragment the receiver holds is answered once it is released.
    """
    server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
    received = Receiver(url=f"http://127.0.0.1:{server.server_address[1]}")

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            body = json.loads(self.rfile.read(int(self.headers["content-length"] or 0)) or b"{}")
            headers = {name.lower(): value for name, value in self.headers.items()}
            if delay:
                received.record(Delivery(self.path, headers, body))
                time.sleep(delay)
            try:
                received.await_release(json.dumps(body))
                if self.path == "/v1/chat/completions":
                    status, reply = completion(body)
                elif self.path == "/mcp":
                    status, reply = mcp_reply(body)
                else:
                    status, reply = 200, {}
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps(reply).encode())
            finally:
                if not delay:
                    received.record(Delivery(self.path, headers, body))

        def do_GET(self) -> None:
            """Refuse the MCP client's optional event stream; every answer is a POST reply."""
            self.send_error(405)

        def log_message(self, format: str, *args: object) -> None:
            """Keep per-request access lines out of the test output."""

    server.RequestHandlerClass = Handler
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield received
    finally:
        server.shutdown()


@pytest.fixture
def private_tmp(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """An empty ``TMPDIR``, where a declared ``WyrdState``'s private files land."""
    (tmp_path / "tmp").mkdir()
    monkeypatch.setenv("TMPDIR", str(tmp_path / "tmp"))
    return tmp_path / "tmp"


@pytest.fixture(scope="session")
def receiver() -> Iterator[Receiver]:
    """Serve the session's model provider and Operator hook endpoint."""
    with serving() as received:
        yield received


@pytest.fixture(scope="session")
def wyrd_server(receiver: Receiver) -> Iterator[WyrdTestServer]:
    """The session's server, with Verifiers running and the judge on the local receiver."""
    with WyrdTestServer(verification_runtime=True, provider_base_url=receiver.url) as server:
        yield server


@pytest.fixture(scope="session")
def cards(wyrd_server: WyrdTestServer) -> Cards:
    """The session administrator's registry client, resolved from the environment."""
    return Cards()


@pytest.fixture(scope="session")
def bifrost(wyrd_server: WyrdTestServer) -> Bifrost:
    """The session administrator's query-only Bifrost client."""
    return Bifrost()


@pytest.fixture(scope="session")
def other_tenant(wyrd_server: WyrdTestServer) -> str:
    """A second tenant on the session server, for isolation stories."""
    return wyrd_server.seed_tenant("other-tenant")


@pytest.fixture(scope="session")
def viewer_key(wyrd_server: WyrdTestServer) -> str:
    """An API key whose principal may read but holds no write or ``verifier:run`` grant."""
    return wyrd_server.bootstrap_service(["viewer"], name="viewer")


@pytest.fixture(scope="session")
def assistant_bundle(wyrd_server: WyrdTestServer, tmp_path_factory: pytest.TempPathFactory) -> Path:
    """The ``assistant`` Service, registered with a fitted latency baseline and downloaded."""
    return registered_assistant(WyrdClient(), tmp_path_factory.mktemp("assistant"), wyrd_server)


def registered_assistant(
    client: WyrdClient, destination: Path, fitted_by: WyrdTestServer | None = None
) -> Path:
    """Register the ``assistant`` Service as ``client`` and download it.

    Its agent checks call the gateway, so their model is deployed there first.
    With ``fitted_by``, the download waits for the latency baseline, which that
    server can only observe in its fixture tenant.
    """
    cards = Cards(client)
    configure_gateway(client)
    declare(cards, "cards/latency_baseline/latency-baseline.yaml")
    declare(cards, "cards/verify_in_real_time/latency-model.yaml")
    registered = declare(cards, "cards/verify_in_real_time/assistant.yaml")
    if fitted_by is not None:
        fitted_by.wait_for_baseline(str(registered["latency-drift"].uid), BASELINE_TIMEOUT_SECONDS)
    return pull(cards, "assistant", destination)


@pytest.fixture(scope="session")
def assistant_key(wyrd_server: WyrdTestServer, assistant_bundle: Path) -> str:
    """A key for the ``assistant`` Service's runtime account, holding only ``workload``."""
    return service_key("assistant")


@pytest.fixture
def assistant(assistant_bundle: Path, assistant_key: str) -> WyrdState:
    """The hydrated ``assistant`` Service, acting as its own key."""
    return hydrated(assistant_bundle, WyrdClient(credential=assistant_key))


@pytest.fixture
def unfitted_assistant(wyrd_server: WyrdTestServer, cards: Cards, tmp_path: Path) -> WyrdState:
    """A Service whose bound ``tier-drift`` baseline can never be fitted, acting as its own key."""
    declare(cards, "cards/latency_baseline/latency-baseline.yaml")
    declare(cards, "cards/verify_in_real_time/latency-model.yaml")
    declare(cards, "cards/verify_in_real_time/unfitted-assistant.yaml")
    bundle = pull(cards, "unfitted-assistant", tmp_path)
    return hydrated(bundle, WyrdClient(credential=service_key("unfitted-assistant")))


@contextmanager
def watching(
    tmp_path: Path, service: str, verifier: str, *, fitted: bool = True
) -> Generator[Watch]:
    """Deploy the scheduled-drift ``service`` on a server of its own until exit.

    The server's ``on-call-hooks`` connection points at a hook of its own,
    ``verifier``'s baseline is fitted unless ``fitted`` is false (a Custom
    Verifier has none), and the Service is hydrated with Bifrost started
    under its own key.
    """
    with (
        serving() as hooks,
        WyrdTestServer(verification_runtime=True, mutate_env=False) as server,
    ):
        admin = client_of(server)
        OperatorConnections(admin).create(
            {
                "provider": "http",
                "name": "on-call-hooks",
                "origin": hooks.url,
                "auth": {"scheme": "bearer", "token": ON_CALL_TOKEN},
            }
        )
        cards = Cards(admin)
        declare(cards, "cards/latency_baseline/latency-baseline.yaml")
        registered = declare(cards, f"cards/scheduled_drift_alerts_operator/{service}.yaml")
        if fitted:
            server.wait_for_baseline(str(registered[verifier].uid), BASELINE_TIMEOUT_SECONDS)
        root = registered[service]
        key = service_key(service, admin)
        state = WyrdState.from_path(pull(cards, service, tmp_path), client_of(server, key))
        state.start_bifrost()
        [binding_id] = binding_ids(cards, root)
        try:
            yield Watch(server, state, root, binding_id, hooks, verifier)
        finally:
            state.shutdown()


@pytest.fixture
def latency_watch(tmp_path: Path) -> Iterator[Watch]:
    """The ``latency-watch`` Service with its PSI ``latency-shift`` Verifier fitted."""
    with watching(tmp_path, "latency-watch", "latency-shift") as watch:
        yield watch


@pytest.fixture
def latency_steady(tmp_path: Path) -> Iterator[Watch]:
    """The ``latency-steady`` Service with its SPC ``latency-control`` Verifier fitted."""
    with watching(tmp_path, "latency-steady", "latency-control") as watch:
        yield watch


@pytest.fixture
def latency_budget(tmp_path: Path) -> Iterator[Watch]:
    """The ``latency-budget`` Service with its two-slot Custom ``latency-error-budget`` Verifier."""
    with watching(tmp_path, "latency-budget", "latency-error-budget", fitted=False) as watch:
        yield watch


@pytest.fixture(scope="session")
def observed_bundle(
    wyrd_server: WyrdTestServer, cards: Cards, tmp_path_factory: pytest.TempPathFactory
) -> Path:
    """The ``observed-service`` graph, registered and downloaded."""
    declare(cards, "cards/observe_a_run/observed-model.yaml")
    declare(cards, "cards/observe_a_run/observed-service.yaml")
    return pull(cards, "observed-service", tmp_path_factory.mktemp("observed"))


@pytest.fixture(scope="session")
def observed_key(observed_bundle: Path) -> str:
    """A key for the ``observed-service`` runtime account, holding only ``workload``."""
    return service_key("observed-service")


@pytest.fixture
def observed(observed_bundle: Path, observed_key: str) -> WyrdState:
    """A fresh state of the ``observed-service`` acting as its own key; Bifrost is not started."""
    return hydrated(observed_bundle, WyrdClient(credential=observed_key))


@pytest.fixture
def observed_with_bifrost(observed: WyrdState) -> Iterator[WyrdState]:
    """The ``observed-service`` state with Bifrost started under the Service's own key."""
    observed.start_bifrost()
    yield observed
    observed.shutdown()


@pytest.fixture
def otlp_environment(wyrd_server: WyrdTestServer, monkeypatch: pytest.MonkeyPatch) -> None:
    """Point every stock OTLP exporter at the deployment's Wyrd gRPC address and key."""
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_ENDPOINT", os.environ["WYRD_GRPC_URL"])
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_INSECURE", "true")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_HEADERS", f"x-wyrd-api-key={wyrd_server.api_key}")


@pytest.fixture(scope="session")
def query_table(wyrd_server: WyrdTestServer) -> str:
    """A ``bifrost.datasets`` table holding rows 1-3, written and published through the SDK."""
    fqn = "bifrost.datasets.query_rows"
    writer = Bifrost(TableConfig(QueryRow, fqn))
    assert writer.register() == "created"
    for row_id, value in ((1, "one"), (2, "two"), (3, "three")):
        writer.insert({"id": row_id, "value": value})
    writer.flush()
    writer.shutdown()
    # Publish the flushed rows so every query journey reads them.
    wyrd_server.flush_bifrost()
    return fqn


@pytest.fixture
def metadata_capture(wyrd_server: WyrdTestServer) -> Iterator[None]:
    """Gateway call metadata captured for one test, the session's policy restored after it."""
    gateway = Gateway(client_of(wyrd_server))
    previous = gateway.capture_policy()
    gateway.put_capture_policy({"mode": "metadata", "payload_fields": []})
    yield
    gateway.put_capture_policy(
        {"mode": previous["mode"], "payload_fields": previous["payload_fields"]}
    )


@pytest.fixture
def gateway_server(wyrd_server: WyrdTestServer) -> Iterator[tuple[WyrdTestServer, Receiver]]:
    """Server whose built-in adapters reach a recording mock upstream.

    The server leaves the session endpoints in the environment untouched, so
    every call to it passes an explicit client.
    """
    with upstream() as recorded, pytest.MonkeyPatch.context() as env:
        env.setenv("WYRD_TEST_GATEWAY_PROVIDER_KEY", PROVIDER_KEY)
        with WyrdTestServer(provider_base_url=recorded.url, mutate_env=False) as server:
            yield server, recorded
