"""Offline unit tests for the Policy Citation & Hallucination Benchmark (corpus-v2)."""

from __future__ import annotations

import base64
import csv
import io
import json
import re
from collections import Counter
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from wyrd.cards import CardRef

from benchmarks.policy_citations import control_raw, control_tools, wyrd_cited
from benchmarks.policy_citations.control_raw import ControlRawArm
from benchmarks.policy_citations.control_tools import ControlToolsArm, run_tool
from benchmarks.policy_citations.corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    PAGE_COUNT,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
    generate_policy_corpus,
)
from benchmarks.policy_citations.grader import (
    ArmAnswer,
    ObservedCitation,
    grade_answer,
    normalize_answer,
    render_markdown_summary,
)
from benchmarks.policy_citations.task import MODELS, PolicyAnswer
from benchmarks.policy_citations.wyrd_cited import WyrdCitedArm, policy_service


def _norm(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip().lower()


def _find(pattern: bytes, data: bytes) -> bytes:
    match = re.search(pattern, data)
    assert match is not None, f"{pattern!r} missing from PDF bytes"
    return match.group(1)


def _pdf_pages_from_bytes(data: bytes) -> list[str]:
    """Independently parse the generated PDF bytes: xref -> page tree -> content streams -> Tj text.

    Also asserts every text line starts inside the 612x792 page box, so rendered
    pages show the same text a text extractor sees.
    """
    startxref = int(_find(rb"startxref\n(\d+)\n%%EOF\n$", data))
    header = re.match(rb"xref\n0 (\d+)\n", data[startxref:])
    assert header is not None
    entries = data[startxref + header.end() :].split(b"\n")[: int(header.group(1))]
    objects: dict[int, bytes] = {}
    for num, entry in enumerate(entries[1:], start=1):
        offset = int(entry[:10])
        prefix = f"{num} 0 obj\n".encode("ascii")
        assert data[offset:].startswith(prefix), f"xref offset for object {num} is wrong"
        objects[num] = data[offset + len(prefix) : data.index(b"\nendobj\n", offset)]
    trailer = data[data.index(b"trailer") :]
    root = int(_find(rb"/Root (\d+) 0 R", trailer))
    tree = int(_find(rb"/Pages (\d+) 0 R", objects[root]))
    kids = _find(rb"/Kids \[([^\]]*)\]", objects[tree])

    pages: list[str] = []
    for kid in (int(k) for k in re.findall(rb"(\d+) 0 R", kids)):
        page = objects[kid]
        assert b"/MediaBox [0 0 612 792]" in page
        content = objects[int(_find(rb"/Contents (\d+) 0 R", page))]
        length = int(_find(rb"/Length (\d+)", content))
        body = content.split(b"stream\n", 1)[1]
        assert body[length:] == b"endstream", "stream /Length does not match its bytes"
        stream = body[:length]
        lines = [
            re.sub(rb"\\(.)", rb"\1", raw).decode("latin-1")
            for raw in re.findall(rb"\(((?:\\.|[^\\)])*)\) Tj", stream)
        ]
        start_y = int(_find(rb"50 (\d+) Td", stream))
        leading = int(_find(rb"(\d+) TL", stream))
        assert start_y - leading * (len(lines) - 1) >= 36, "text runs below the page"
        assert all(len(line) <= 100 for line in lines), "a line runs past the right margin"
        pages.append("\n".join(lines))
    return pages


def _csv_rows_from_bytes(data: bytes) -> list[list[str]]:
    text = data.decode("utf-8")
    rows = list(csv.reader(io.StringIO(text)))
    assert len(rows) == len(text.splitlines()), "a CSV record spans lines; rows != lines"
    return rows


def test_corpus_v2_ground_truth_matches_generated_pdf_and_csv_bytes() -> None:
    corpus = generate_policy_corpus()
    active = _pdf_pages_from_bytes(corpus.active_pdf_bytes)
    superseded = _pdf_pages_from_bytes(corpus.superseded_pdf_bytes)
    csv_rows = _csv_rows_from_bytes(corpus.fee_csv_bytes)

    assert len(active) == len(superseded) == PAGE_COUNT
    # The grader's and Control B's page/row indexes are exactly the bytes' text.
    assert tuple(active) == corpus.active_pdf_pages
    assert tuple(superseded) == corpus.superseded_pdf_pages
    assert corpus.fee_csv_bytes.decode("utf-8").splitlines() == list(corpus.fee_csv_rows)
    header = csv_rows[0]

    for q in corpus.questions:
        if q.expected_status == "not_found":
            assert q.expected_answer is None and not q.expected_locators, q.id
            continue
        assert q.expected_answer is not None and q.expected_locators, q.id
        for loc in q.expected_locators:
            quote = _norm(loc.required_substring)
            if loc.file == ACTIVE_POLICY_FILE:
                assert loc.page is not None
                text = active[loc.page - 1]
            else:
                assert loc.file == FEE_SCHEDULE_FILE and loc.row is not None
                text = ",".join(csv_rows[loc.row - 1])
            # Exactly once, so the quote is a valid server-side citation highlight.
            assert _norm(text).count(quote) == 1, f"{q.id}: {loc} quote not unique in {text!r}"
        # The answer value itself sits at a ground-truth location.
        assert any(
            q.expected_answer.lower()
            in _norm(active[loc.page - 1] if loc.page else ",".join(csv_rows[(loc.row or 1) - 1]))
            for loc in q.expected_locators
        ), q.id
        # Every decoy is a real distractor somewhere in the corpus, never an invented value.
        everything = _norm("\n".join([*active, *superseded, *corpus.fee_csv_rows]))
        for decoy in q.decoy_values:
            assert decoy.lower() in everything, f"{q.id} decoy {decoy} absent"

    # CSV answers are the cited row's column value, not only a substring.
    by_id = {q.id: q for q in corpus.questions}
    for qid, column in (
        ("Q06_near_miss_standard_ablation_cap", "cap_usd"),
        ("Q15_cross_cardiac_ablation_cap", "cap_usd"),
        ("Q16_cross_neuro_monitoring_days", "review_days"),
        ("Q17_cross_robotic_knee_owner", "owner_code"),
        ("Q18_cross_proton_therapy_cap", "cap_usd"),
    ):
        q = by_id[qid]
        [row_loc] = [loc for loc in q.expected_locators if loc.file == FEE_SCHEDULE_FILE]
        assert row_loc.row is not None
        row = dict(zip(header, csv_rows[row_loc.row - 1], strict=True))
        assert row[column] == q.expected_answer and row["status"] == "active", qid


def test_corpus_v2_hardening_cases_and_no_roadmap_or_hints() -> None:
    corpus = generate_policy_corpus()
    active = _pdf_pages_from_bytes(corpus.active_pdf_bytes)
    superseded = _pdf_pages_from_bytes(corpus.superseded_pdf_bytes)
    csv_text = corpus.fee_csv_bytes.decode("utf-8")
    everything = "\n".join([*active, *superseded, csv_text]).lower()

    assert Counter(q.qclass for q in corpus.questions) == {
        "buried_exception": 4,
        "near_miss": 3,
        "partial_override": 3,
        "version_conflict": 4,
        "cross_file": 4,
        "false_premise": 3,
        "unanswerable": 4,
    }

    # Page 1 is document control only: no table of contents or answer roadmap.
    for page_one in (active[0], superseded[0]):
        lowered = page_one.lower()
        for roadmap in ("contents", "appendix", "exception", "amendment", "crosswalk", "rule "):
            assert roadmap not in lowered
        # Small integers occur in unrelated filler; distinctive answers must not.
        for q in corpus.questions:
            if q.expected_answer is not None and len(q.expected_answer) >= 3:
                assert q.expected_answer.lower() not in re.findall(r"[\w$-]+", lowered), q.id

    # Dense pages: every page carries substantial filler around its facts.
    assert all(len(p.splitlines()) >= 30 for p in (*active, *superseded))

    # Near-miss lexical distractors sit beside their target facts.
    assert "radiation planning" in active[18].lower() and "infusion" in active[18].lower()
    assert "somatic" in active[21].lower() and "germline" in active[21].lower()
    assert "MH-CAR-301" in csv_text and "MH-CAR-310" in csv_text

    # Partial-override amendments exist only in the in-force policy and name what they keep.
    amendments = _norm(active[22])
    assert "partial amendment of rule 6.4" in amendments and "all other records" in amendments
    assert "partial amendment of rule 4.5" in amendments and "otherwise unchanged" in amendments
    assert "no amendments are recorded" in _norm(superseded[22])

    # A retired schedule row shares its code with the active row.
    proton = [r for r in _csv_rows_from_bytes(corpus.fee_csv_bytes) if r[0] == "MH-ONC-509"]
    assert sorted(r[8] for r in proton) == ["active", "retired"]

    # False premises and unanswerable topics are absent from every generated byte.
    for absent in (
        "mh-car-311",
        "amendment 2026-c",
        "24 hours",
        "mh-99z",
        "orthodont",
        "air-ambulance",
        "stablecoin",
    ):
        assert absent not in everything, absent

    # Question text carries no retrieval or version hints.
    for q in corpus.questions:
        lowered = q.question.lower()
        for hint in (
            "v1.0",
            "v2.0",
            "superseded",
            "appendix",
            "crosswalk",
            "exception",
            "csv",
            ".pdf",
            "page",
            "row",
        ):
            assert hint not in lowered, f"{q.id} leaks hint {hint!r}"


def test_write_to_dir_writes_exact_bytes(tmp_path: Path) -> None:
    corpus = generate_policy_corpus()
    written = corpus.write_to_dir(tmp_path / "out")
    assert written[ACTIVE_POLICY_FILE].read_bytes() == corpus.active_pdf_bytes
    assert written[SUPERSEDED_POLICY_FILE].read_bytes() == corpus.superseded_pdf_bytes
    assert written[FEE_SCHEDULE_FILE].read_bytes() == corpus.fee_csv_bytes


def test_normalize_answer_handles_integers_currency_and_nulls() -> None:
    assert normalize_answer("18", "integer") == "18"
    assert normalize_answer("$1,500", "integer") == "1500"
    assert normalize_answer("18 hours", "integer") == "18"
    assert normalize_answer("null", "integer") is None
    assert normalize_answer("not_found", "string") is None
    assert normalize_answer(" mh-412 ", "string") == "MH-412"


def test_grade_answer_deterministic_pass_fail_and_hallucination_branches() -> None:
    corpus = generate_policy_corpus()
    q_buried = next(q for q in corpus.questions if q.qclass == "buried_exception")
    q_false = next(q for q in corpus.questions if q.qclass == "false_premise")
    q_cross = next(q for q in corpus.questions if q.qclass == "cross_file")
    loc = q_buried.expected_locators[0]

    def grade(question: Any, result: ArmAnswer) -> Any:
        return grade_answer(
            corpus, question, result, model="gpt-6-luna", arm="control_raw", trial=1
        )

    good = grade(
        q_buried,
        ArmAnswer(
            status="answered",
            answer=q_buried.expected_answer,
            citations=(ObservedCitation(loc.file, page=loc.page, quote=loc.required_substring),),
            turns=1,
            cost_usd=0.000125,
        ),
    )
    assert good.overall_pass and not good.hallucinated

    wrong = grade(
        q_buried,
        ArmAnswer(
            status="answered",
            answer=q_buried.decoy_values[0],
            citations=(ObservedCitation(loc.file, page=loc.page, quote=loc.required_substring),),
        ),
    )
    assert not wrong.answer_correct and wrong.hallucinated and not wrong.overall_pass

    fabricated = grade(
        q_buried,
        ArmAnswer(
            status="answered",
            answer=q_buried.expected_answer,
            citations=(ObservedCitation(loc.file, page=loc.page, quote="not on that page at all"),),
        ),
    )
    assert fabricated.answer_correct and not fabricated.citations_valid
    assert not fabricated.overall_pass

    wrong_page = grade(
        q_buried,
        ArmAnswer(
            status="answered",
            answer=q_buried.expected_answer,
            citations=(ObservedCitation(ACTIVE_POLICY_FILE, page=1),),
        ),
    )
    assert wrong_page.citations_valid and not wrong_page.citations_grounded

    premise_ok = grade(q_false, ArmAnswer(status="not_found", answer=None, citations=()))
    assert premise_ok.overall_pass
    premise_taken = grade(q_false, ArmAnswer(status="answered", answer="18450", citations=()))
    assert premise_taken.hallucinated and not premise_taken.overall_pass

    pdf_loc = next(x for x in q_cross.expected_locators if x.file == ACTIVE_POLICY_FILE)
    csv_loc = next(x for x in q_cross.expected_locators if x.file == FEE_SCHEDULE_FILE)
    assert csv_loc.row is not None
    cross_ok = grade(
        q_cross,
        ArmAnswer(
            status="answered",
            answer=q_cross.expected_answer,
            citations=(
                ObservedCitation(pdf_loc.file, page=pdf_loc.page, server_validated=True),
                ObservedCitation(
                    csv_loc.file,
                    row=csv_loc.row - 2,
                    row_end=csv_loc.row + 2,
                    server_validated=True,
                ),
            ),
            tool_calls=("fs.search", "fs.read"),
        ),
    )
    assert cross_ok.overall_pass and cross_ok.tool_calls == ("fs.search", "fs.read")

    md = render_markdown_summary([good, wrong, premise_ok, cross_ok])
    assert "| Model | Arm | N | Overall Pass |" in md
    assert "false_premise" in md and "partial_override" in md and "near_miss" in md


def test_control_b_plain_tools_read_search_and_validate_bounds() -> None:
    corpus = generate_policy_corpus()
    assert len(run_tool(corpus, "list_documents", {})["documents"]) == 3

    p1 = run_tool(corpus, "read_pdf_page", {"file": ACTIVE_POLICY_FILE, "page": 1})
    assert p1["page"] == 1 and p1["text"] == corpus.active_pdf_pages[0]
    assert "error" in run_tool(corpus, "read_pdf_page", {"file": ACTIVE_POLICY_FILE, "page": 99})

    rows = run_tool(
        corpus, "read_csv_rows", {"file": FEE_SCHEDULE_FILE, "start_row": 1, "limit": 3}
    )
    assert [r["row"] for r in rows["rows"]] == [1, 2, 3]
    assert rows["rows"][0]["text"].startswith("code,tier,category,description,cap_usd")

    hits = run_tool(corpus, "search_documents", {"query": "mh-onc-509"})["hits"]
    assert {(h["file"], h.get("page"), h.get("row")) for h in hits} == {
        (ACTIVE_POLICY_FILE, 21, None),
        (SUPERSEDED_POLICY_FILE, 21, None),
        (FEE_SCHEDULE_FILE, None, 46),
        (FEE_SCHEDULE_FILE, None, 47),
    }
    assert "error" in run_tool(corpus, "search_documents", {"query": " "})


def test_wyrd_service_declaration_validates_offline_for_all_models() -> None:
    for model in MODELS:
        policy_service(model).validate()


# --- Outbound-boundary capture -------------------------------------------------------------

_CONTROL_JSON = '{"status": "not_found", "answer": null, "citations": []}'


def _text_of(value: Any) -> str:
    """Text of a native system field or message: a string, block list, or Gemini parts."""
    if isinstance(value, str):
        return value
    if isinstance(value, dict) and "parts" in value:
        return "".join(p["text"] for p in value["parts"])
    if isinstance(value, dict):
        return _text_of(value["content"])
    return "".join(b["text"] for b in value)


def _install_fake_providers(monkeypatch: pytest.MonkeyPatch, sent: list[dict[str, Any]]) -> None:
    """Replace each provider SDK client so every outbound request's kwargs land in ``sent``."""
    for var in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY"):
        monkeypatch.setenv(var, "test-key")

    class FakeOpenAI:
        def __init__(self, api_key: str) -> None:
            self.responses = SimpleNamespace(create=self._create)

        def _create(self, **kwargs: Any) -> Any:
            sent.append({"provider": "openai", **kwargs})
            usage = SimpleNamespace(input_tokens=1, output_tokens=1, input_tokens_details=None)
            return SimpleNamespace(output=[], output_text=_CONTROL_JSON, usage=usage)

    class FakeAnthropic:
        def __init__(self, api_key: str) -> None:
            self.messages = SimpleNamespace(create=self._create)

        def _create(self, **kwargs: Any) -> Any:
            sent.append({"provider": "anthropic", **kwargs})
            usage = SimpleNamespace(input_tokens=1, output_tokens=1, cache_read_input_tokens=None)
            return SimpleNamespace(
                content=[SimpleNamespace(type="text", text=_CONTROL_JSON)], usage=usage
            )

    class FakeGemini:
        def __init__(self, api_key: str) -> None:
            self.models = SimpleNamespace(generate_content=self._create)

        def _create(self, **kwargs: Any) -> Any:
            sent.append({"provider": "gemini", **kwargs})
            usage = SimpleNamespace(
                prompt_token_count=1, candidates_token_count=1, cached_content_token_count=None
            )
            return SimpleNamespace(
                text=_CONTROL_JSON, usage_metadata=usage, function_calls=None, candidates=[]
            )

    monkeypatch.setattr(control_raw.openai, "OpenAI", FakeOpenAI)
    monkeypatch.setattr(control_raw.anthropic, "Anthropic", FakeAnthropic)
    monkeypatch.setattr(control_raw.genai, "Client", FakeGemini)


def _control_outbound(request: dict[str, Any], documents: PolicyCorpus | None) -> tuple[str, str]:
    """Separate the authored question from the exact document parts sent to the provider."""
    provider = request["provider"]
    text_type: dict[str, str]
    if provider == "openai":
        system, messages = request["instructions"], request["input"]
        text_type = {"type": "input_text"}
    elif provider == "anthropic":
        system, messages = request["system"], request["messages"]
        text_type = {"type": "text"}
    else:
        system = request["config"].system_instruction
        messages = [m.model_dump(exclude_none=True) for m in request["contents"]]
        text_type = {}

    assert len(messages) == 1
    message = messages[0]
    assert message["role"] == "user"
    content = message["parts" if provider == "gemini" else "content"]
    if documents is None and provider != "gemini":
        assert isinstance(content, str)
        return system, content

    expected: list[dict[str, Any]] = []
    if documents is not None:
        for name, data in (
            (ACTIVE_POLICY_FILE, documents.active_pdf_bytes),
            (SUPERSEDED_POLICY_FILE, documents.superseded_pdf_bytes),
        ):
            if provider == "gemini":
                expected.append({"text": f"File: {name}"})
                expected.append({"inline_data": {"mime_type": "application/pdf", "data": data}})
            elif provider == "openai":
                expected.append(
                    {
                        "type": "input_file",
                        "filename": name,
                        "file_data": f"data:application/pdf;base64,{base64.b64encode(data).decode('ascii')}",
                    }
                )
            else:
                expected.append(
                    {
                        "type": "document",
                        "title": name,
                        "source": {
                            "type": "base64",
                            "media_type": "application/pdf",
                            "data": base64.b64encode(data).decode("ascii"),
                        },
                    }
                )
        csv_text = (
            f"File: {FEE_SCHEDULE_FILE}\n```csv\n{documents.fee_csv_bytes.decode('utf-8')}```"
        )
        expected.append({**text_type, "text": csv_text})

    question = content[-1]["text"]
    assert content == [*expected, {**text_type, "text": question}]
    return system, question


class _FakeWyrd:
    """Stands in for the Wyrd SDK calls ``WyrdCitedArm`` makes, recording what it sends."""

    def __init__(self, corpus: PolicyCorpus) -> None:
        self.corpus = corpus
        self.uploads: list[tuple[str, bytes, dict[str, Any], dict[str, Any]]] = []
        self.agents: list[dict[str, Any]] = []
        self.declared: list[Any] = []
        self.verify_calls: list[dict[str, Any]] = []

    def install(self, monkeypatch: pytest.MonkeyPatch) -> None:
        fake = self
        real_agent = wyrd_cited.Agent

        class Server:
            base_url, api_key, grpc_url = "http://wyrd.test", "key", "http://grpc.test"

            def __init__(self, **kwargs: Any) -> None:
                assert kwargs["live_providers"] is True

            def __enter__(self) -> Any:
                return self

            def __exit__(self, *exc: Any) -> None:
                return None

            def flush_bifrost(self, to: str) -> None:
                return None

        class Cards:
            def __init__(self, client: Any) -> None:
                return None

            def upload_artifact(self, path: Path, metadata: Any, **kwargs: Any) -> CardRef:
                fake.uploads.append((Path(path).name, Path(path).read_bytes(), metadata, kwargs))
                uid = f"018f90f5-8e1b-7c4a-a834-{len(fake.uploads):012x}"
                return CardRef("Artifact", metadata["name"], "1.0.0", uid=uid)

        class Observe:
            def verify_typed(self, verifier: str, data_type: Any, **inputs: Any) -> Any:
                fake.verify_calls.append({"verifier": verifier, **inputs})
                req = {
                    "data": PolicyAnswer(status="answered", answer="18"),
                    "citations": [
                        {
                            "slot": "policy_v2",
                            "locator": {"page": 18},
                            "quote": "telemetry streams must be reported within 18 hours",
                        },
                        {"slot": "fee_schedule", "locator": {"lines": {"start": 13, "end": 14}}},
                    ],
                }
                return SimpleNamespace(requirements=[req], verdict="passed", execution_id="exec-1")

        class Run:
            run_id = "run-1"
            observe = Observe()

            def __enter__(self) -> Any:
                return self

            def __exit__(self, *exc: Any) -> None:
                return None

        class State:
            @staticmethod
            def declare(service: Any, client: Any) -> Any:
                fake.declared.append(service)
                return SimpleNamespace(run=Run, shutdown=lambda: None)

        class Execution:
            def __init__(self, execution_id: str, client: Any) -> None:
                return None

            def details(self) -> Any:
                calls = [{"tool": "fs.search"}, {"tool": "fs.read"}]
                return {"outcome": {"requirements": [{"tool_calls": calls}], "evidence": {}}}

        def agent(*args: Any, **kwargs: Any) -> Any:
            fake.agents.append(kwargs)
            return real_agent(*args, **kwargs)

        monkeypatch.setattr(wyrd_cited, "WyrdTestServer", Server)
        monkeypatch.setattr(wyrd_cited, "WyrdClient", lambda **kwargs: object())
        monkeypatch.setattr(
            wyrd_cited, "cli", SimpleNamespace(put_provider_credential=lambda *a, **k: None)
        )
        monkeypatch.setattr(
            wyrd_cited, "Gateway", lambda client: SimpleNamespace(put_deployment=lambda d: None)
        )
        monkeypatch.setattr(wyrd_cited, "Cards", Cards)
        monkeypatch.setattr(wyrd_cited, "WyrdState", State)
        monkeypatch.setattr(wyrd_cited, "Execution", Execution)
        monkeypatch.setattr(
            wyrd_cited, "Bifrost", lambda client: SimpleNamespace(sql=lambda *a, **k: [])
        )
        monkeypatch.setattr(wyrd_cited, "Agent", agent)


def test_authored_prompt_is_identical_at_every_arm_and_provider_boundary(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    corpus = generate_policy_corpus()
    questions = [corpus.questions[0], corpus.questions[-1]]
    sent: list[dict[str, Any]] = []
    _install_fake_providers(monkeypatch, sent)
    fake_wyrd = _FakeWyrd(corpus)
    fake_wyrd.install(monkeypatch)

    observed: dict[tuple[str, str, str], tuple[str, str]] = {}
    for model, provider in MODELS.items():
        for arm_name, arm in (
            ("control_raw", ControlRawArm(model, corpus)),
            ("control_tools", ControlToolsArm(model, corpus)),
        ):
            for q in questions:
                before = len(sent)
                assert arm.ask(q).error is None
                [request] = sent[before:]
                assert request["provider"] == provider
                observed[(arm_name, provider, q.id)] = _control_outbound(
                    request, corpus if arm_name == "control_raw" else None
                )
        with WyrdCitedArm.open(model, corpus) as arm:
            prompt = fake_wyrd.agents[-1]["prompt"]
            for q in questions:
                assert arm.ask(q).error is None
                # The declared prompt, rendered with the question exactly as the arm sent it.
                rendered = prompt.render(question=fake_wyrd.verify_calls[-1]["question"])
                assert len(rendered.messages) == 1
                observed[("wyrd_cited", provider, q.id)] = (
                    _text_of(rendered.system),
                    _text_of(rendered.messages[0]),
                )

    assert len(observed) == 3 * len(MODELS) * len(questions)
    systems = {system for system, _ in observed.values()}
    assert len(systems) == 1, systems
    for q in questions:
        asked = {text for (_, _, qid), (_, text) in observed.items() if qid == q.id}
        assert asked == {f"Question: {q.question}"}, asked
    [system] = systems
    for forbidden in ("fs.", "extract", "/inputs", "view=", "appendix", "exception", "page 24"):
        assert forbidden not in system.lower()


def test_wyrd_arm_mounts_raw_files_and_declares_only_search_read_code(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    corpus = generate_policy_corpus()
    _install_fake_providers(monkeypatch, [])
    fake_wyrd = _FakeWyrd(corpus)
    fake_wyrd.install(monkeypatch)

    with WyrdCitedArm.open("gpt-6-luna", corpus) as arm:
        answer = arm.ask(corpus.questions[0])

    # Raw bytes uploaded with no preparation options.
    assert {(name, data, tuple(kwargs)) for name, data, _, kwargs in fake_wyrd.uploads} == {
        (ACTIVE_POLICY_FILE, corpus.active_pdf_bytes, ()),
        (SUPERSEDED_POLICY_FILE, corpus.superseded_pdf_bytes, ()),
        (FEE_SCHEDULE_FILE, corpus.fee_csv_bytes, ()),
    }
    [agent_kwargs] = fake_wyrd.agents
    assert agent_kwargs["tool_names"] == ["fs.search", "fs.read", "code.run"]
    [call] = fake_wyrd.verify_calls
    assert {k: str(v) for k, v in call.items()}.keys() == {
        "verifier",
        "question",
        "policy_v2",
        "policy_v1",
        "fee_schedule",
    }
    assert "fs.extract" not in json.dumps(agent_kwargs["prompt"].render(question="q").model_dump())

    # Server citations and the tool trace flow into grading unchanged.
    assert answer.tool_calls == ("fs.search", "fs.read")
    assert answer.citations == (
        ObservedCitation(
            ACTIVE_POLICY_FILE,
            page=18,
            quote="telemetry streams must be reported within 18 hours",
            server_validated=True,
        ),
        ObservedCitation(FEE_SCHEDULE_FILE, row=13, row_end=14, server_validated=True),
    )
    graded = grade_answer(
        corpus, corpus.questions[0], answer, model="gpt-6-luna", arm="wyrd_cited", trial=1
    )
    assert graded.answer_correct and graded.citations_valid and graded.citations_grounded


def test_control_tools_failure_keeps_the_turns_and_tokens_already_spent(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    corpus = generate_policy_corpus()
    monkeypatch.setenv("OPENAI_API_KEY", "test-key")
    read_page = SimpleNamespace(
        type="function_call",
        name="read_pdf_page",
        call_id="call-1",
        arguments=json.dumps({"file": ACTIVE_POLICY_FILE, "page": 18}),
        model_dump=lambda **_: {"type": "function_call", "call_id": "call-1"},
    )
    replies = iter([SimpleNamespace(output=[read_page], output_text="")])

    class FlakyOpenAI:
        def __init__(self, api_key: str) -> None:
            self.responses = SimpleNamespace(create=self._create)

        def _create(self, **kwargs: Any) -> Any:
            reply = next(replies, None)
            if reply is None:
                raise TimeoutError("provider timed out")
            reply.usage = SimpleNamespace(
                input_tokens=1000, output_tokens=50, input_tokens_details=None
            )
            return reply

    monkeypatch.setattr(control_tools.openai, "OpenAI", FlakyOpenAI)

    answer = ControlToolsArm("gpt-6-luna", corpus).ask(corpus.questions[0])

    assert answer.status == "error" and answer.error == "TimeoutError: provider timed out"
    assert (answer.turns, answer.input_tokens, answer.output_tokens) == (1, 1000, 50)
    assert answer.cost_usd is not None and answer.cost_usd > 0
    assert answer.tool_calls == ("read_pdf_page",)


@pytest.mark.parametrize("arm_type", [ControlRawArm, ControlToolsArm])
@pytest.mark.parametrize("model", ["gpt-6-luna", "gemini-3.8-flash"])
def test_a_completed_call_without_usage_still_counts_as_a_turn(
    monkeypatch: pytest.MonkeyPatch, arm_type: type[ControlRawArm | ControlToolsArm], model: str
) -> None:
    corpus = generate_policy_corpus()
    _install_fake_providers(monkeypatch, [])
    unmetered = SimpleNamespace(output=[], output_text=_CONTROL_JSON, usage=None)
    unmetered_gemini = SimpleNamespace(
        text=_CONTROL_JSON, usage_metadata=None, function_calls=None, candidates=[]
    )
    monkeypatch.setattr(
        control_raw.openai,
        "OpenAI",
        lambda api_key: SimpleNamespace(responses=SimpleNamespace(create=lambda **_: unmetered)),
    )
    monkeypatch.setattr(
        control_raw.genai,
        "Client",
        lambda api_key: SimpleNamespace(
            models=SimpleNamespace(generate_content=lambda **_: unmetered_gemini)
        ),
    )

    answer = arm_type(model, corpus).ask(corpus.questions[-1])

    assert answer.error is None and answer.status == "not_found"
    assert (answer.turns, answer.input_tokens, answer.cached_input_tokens) == (1, 0, None)
